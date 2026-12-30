// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha3

import (
	"encoding/json"
	"reflect"
	"testing"
)

func TestCenterPivotCRDValidation(t *testing.T) {
	t.Parallel()

	v := newCRDValidator(t, "unbounded-cloud.io_sites.yaml")
	for _, spec := range []string{"{}", "{enabled: true}", "{enabled: false}"} {
		obj := centerPivotSite(t, spec)
		assertErrors(t, v.validateCreate(obj), nil)

		data, err := json.Marshal(obj)
		if err != nil {
			t.Fatal(err)
		}

		var site Site
		if err := json.Unmarshal(data, &site); err != nil {
			t.Fatal(err)
		}

		if site.Spec.CenterPivotEnabled() != (spec == "{enabled: true}") {
			t.Fatalf("unexpected installation decision for %s", spec)
		}
	}

	if reflect.TypeFor[SiteComponentSpec]().NumField() != 1 {
		t.Fatal("rollout fields do not belong on Sites")
	}
}

func centerPivotSite(t *testing.T, centerPivot string) map[string]any {
	t.Helper()

	return parseObject(t, `
apiVersion: unbounded-cloud.io/v1alpha3
kind: Site
metadata:
  name: edge
spec:
  nodeCidrs: [10.0.0.0/16]
  podCidrAssignments:
    - cidrBlocks: [10.244.0.0/16]
  components:
    centerPivot: `+centerPivot)
}
