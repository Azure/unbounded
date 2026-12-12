// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha1

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"k8s.io/apiextensions-apiserver/pkg/apis/apiextensions"
	apiextensionsv1 "k8s.io/apiextensions-apiserver/pkg/apis/apiextensions/v1"
	crdvalidation "k8s.io/apiextensions-apiserver/pkg/apis/apiextensions/validation"
	structuralschema "k8s.io/apiextensions-apiserver/pkg/apiserver/schema"
	apiservervalidation "k8s.io/apiextensions-apiserver/pkg/apiserver/validation"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/util/yaml"
)

const (
	signalCRDDir     = "../../../deploy/signal/crd"
	signalExampleDir = "../../../deploy/signal/examples"
)

func TestCertificationCRDsAreStructural(t *testing.T) {
	t.Parallel()

	for _, name := range []string{
		"signal.unbounded-cloud.io_certificationprofiles.yaml",
		"signal.unbounded-cloud.io_certificationruns.yaml",
		"signal.unbounded-cloud.io_certificationsuites.yaml",
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			_, internal := loadSignalCRD(t, name)
			if errs := crdvalidation.ValidateCustomResourceDefinition(context.Background(), internal); len(errs) > 0 {
				t.Fatalf("CRD is invalid: %v", errs.ToAggregate())
			}

			schema, err := apiextensions.GetSchemaForVersion(internal, GroupVersion.Version)
			if err != nil {
				t.Fatalf("get schema: %v", err)
			}

			if _, err := structuralschema.NewStructural(schema.OpenAPIV3Schema); err != nil {
				t.Fatalf("schema is not structural: %v", err)
			}
		})
	}
}

func TestCertificationExampleValidation(t *testing.T) {
	t.Parallel()

	validators := map[string]apiservervalidation.SchemaValidator{}

	for kind, name := range map[string]string{
		"CertificationProfile": "signal.unbounded-cloud.io_certificationprofiles.yaml",
		"CertificationRun":     "signal.unbounded-cloud.io_certificationruns.yaml",
		"CertificationSuite":   "signal.unbounded-cloud.io_certificationsuites.yaml",
	} {
		_, internal := loadSignalCRD(t, name)

		schema, err := apiextensions.GetSchemaForVersion(internal, GroupVersion.Version)
		if err != nil {
			t.Fatalf("get %s schema: %v", kind, err)
		}

		validator, _, err := apiservervalidation.NewSchemaValidator(schema.OpenAPIV3Schema)
		if err != nil {
			t.Fatalf("build %s validator: %v", kind, err)
		}

		validators[kind] = validator
	}

	objects := loadExampleObjects(t, "certification.yaml")
	t.Run("valid example accepted", func(t *testing.T) {
		for _, object := range objects {
			kind := object.GetKind()

			validator, found := validators[kind]
			if !found {
				t.Fatalf("no validator for kind %q", kind)
			}

			if errs := apiservervalidation.ValidateCustomResource(nil, object.Object, validator); len(errs) > 0 {
				t.Errorf("%s rejected: %v", kind, errs.ToAggregate())
				continue
			}

			t.Logf("%s accepted by generated structural schema", kind)
		}
	})

	t.Run("profile without suite rejected", func(t *testing.T) {
		profile := findExampleObject(t, objects, "CertificationProfile").DeepCopy()
		unstructured.RemoveNestedField(profile.Object, "spec", "suite")

		errs := apiservervalidation.ValidateCustomResource(nil, profile.Object, validators["CertificationProfile"])
		if len(errs) == 0 || !strings.Contains(errs.ToAggregate().Error(), "spec.suite") {
			t.Fatalf("errors = %v, want required spec.suite rejection", errs.ToAggregate())
		}

		t.Logf("CertificationProfile rejected without spec.suite: %v", errs.ToAggregate())
	})
}

func loadSignalCRD(t *testing.T, name string) (*apiextensionsv1.CustomResourceDefinition, *apiextensions.CustomResourceDefinition) {
	t.Helper()

	data, err := os.ReadFile(filepath.Join(signalCRDDir, name))
	if err != nil {
		t.Fatalf("read CRD: %v", err)
	}

	var crd apiextensionsv1.CustomResourceDefinition
	if err := yaml.Unmarshal(data, &crd); err != nil {
		t.Fatalf("decode CRD: %v", err)
	}

	apiextensionsv1.SetObjectDefaults_CustomResourceDefinition(&crd)

	var internal apiextensions.CustomResourceDefinition
	if err := apiextensionsv1.Convert_v1_CustomResourceDefinition_To_apiextensions_CustomResourceDefinition(&crd, &internal, nil); err != nil {
		t.Fatalf("convert CRD: %v", err)
	}

	return &crd, &internal
}

func loadExampleObjects(t *testing.T, name string) []*unstructured.Unstructured {
	t.Helper()

	file, err := os.Open(filepath.Join(signalExampleDir, name))
	if err != nil {
		t.Fatalf("open example: %v", err)
	}
	defer file.Close()

	decoder := yaml.NewYAMLOrJSONDecoder(file, 4096)

	var objects []*unstructured.Unstructured

	for {
		var raw json.RawMessage
		if err := decoder.Decode(&raw); err != nil {
			if errors.Is(err, io.EOF) {
				break
			}

			t.Fatalf("decode example: %v", err)
		}

		if len(raw) == 0 {
			continue
		}

		var object unstructured.Unstructured
		if err := json.Unmarshal(raw, &object.Object); err != nil {
			t.Fatalf("decode example object: %v", err)
		}

		objects = append(objects, &object)
	}

	return objects
}

func findExampleObject(t *testing.T, objects []*unstructured.Unstructured, kind string) *unstructured.Unstructured {
	t.Helper()

	for _, object := range objects {
		if object.GetKind() == kind {
			return object
		}
	}

	t.Fatalf("example has no %s", kind)

	return nil
}
