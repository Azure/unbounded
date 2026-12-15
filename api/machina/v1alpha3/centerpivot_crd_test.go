// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha3

import (
	"encoding/json"
	"testing"

	"k8s.io/apimachinery/pkg/runtime"
)

func TestCenterPivotCRDValidation(t *testing.T) {
	t.Parallel()

	v := newCRDValidator(t, "unbounded-cloud.io_sites.yaml")

	tests := []struct {
		name        string
		centerPivot string
		want        []string
	}{
		{
			name: "enabled with two apps",
			centerPivot: `
      enabled: true
      nebraskaURL: https://nebraska.example.com/v1/update
      apps:
        - name: acl-nvidia
          appID: 11111111-2222-3333-4444-555555555555
          defaultTrack: stable
        - name: acl-amd
          appID: 99999999-2222-3333-4444-555555555555`,
		},
		{
			name:        "disabled needs nothing",
			centerPivot: `{enabled: false}`,
		},
		{
			name:        "enabled without apps",
			centerPivot: `{enabled: true, nebraskaURL: "https://nebraska.example.com/v1/update"}`,
			want:        []string{"nebraskaURL and apps are required when centerPivot is enabled"},
		},
		{
			name:        "enabled without a URL",
			centerPivot: `{enabled: true, apps: [{name: acl, appID: app}]}`,
			want:        []string{"nebraskaURL and apps are required when centerPivot is enabled"},
		},
		{
			name:        "an http URL",
			centerPivot: `{nebraskaURL: "http://nebraska.example.com/v1/update"}`,
			want:        []string{"spec.components.centerPivot.nebraskaURL", "must be an https URL with a host"},
		},
		{
			name:        "an https URL without a host",
			centerPivot: `{nebraskaURL: "https:///v1/update"}`,
			want:        []string{"spec.components.centerPivot.nebraskaURL", "must be an https URL with a host"},
		},
		{
			name:        "not a URL",
			centerPivot: `{nebraskaURL: "nebraska.example.com/v1/update"}`,
			want:        []string{"spec.components.centerPivot.nebraskaURL", "must be an https URL with a host"},
		},
		{
			name:        "an https URL with a port and a query",
			centerPivot: `{nebraskaURL: "https://nebraska.example.com:8443/v1/update?secret=s"}`,
		},
		{
			name:        "two apps with one name",
			centerPivot: `{apps: [{name: acl, appID: a}, {name: acl, appID: b}]}`,
			want:        []string{"spec.components.centerPivot.apps[1]", "Duplicate value"},
		},
		{
			name:        "the default deadlines fit the default update timeout",
			centerPivot: `{enabled: true, nebraskaURL: "https://nebraska.example.com/v1/update", apps: [{name: acl, appID: app}]}`,
		},
		{
			name:        "an hour, with the default deadlines",
			centerPivot: `{enabled: true, nebraskaURL: "https://nebraska.example.com/v1/update", apps: [{name: acl, appID: app}], updateTimeout: 1h}`,
			want:        []string{"updateTimeout must fit staging"},
		},
		{
			name: "an hour, with deadlines that fit it",
			centerPivot: `{enabled: true, nebraskaURL: "https://nebraska.example.com/v1/update", apps: [{name: acl, appID: app}],
        updateTimeout: 1h, drainDeadline: 5m, restartDeadline: 5m}`,
		},
		{
			name:        "disabled isn't checked",
			centerPivot: `{enabled: false, updateTimeout: 1h}`,
		},
		{
			name:        "an app without an ID",
			centerPivot: `{apps: [{name: acl}]}`,
			want:        []string{"spec.components.centerPivot.apps[0].appID"},
		},
		// Go decodes every Site's durations, so one that doesn't parse would
		// keep every reader of Sites from listing them, enabled or not.
		{
			name:        "a duration Go can't parse, while disabled",
			centerPivot: `{enabled: false, checkInterval: "1 hour"}`,
			want:        []string{"spec.components.centerPivot.checkInterval"},
		},
		{
			name:        "a duration in days",
			centerPivot: `{settleTime: 1d}`,
			want:        []string{"spec.components.centerPivot.settleTime"},
		},
		{
			name:        "a zero deadline",
			centerPivot: `{statusDeadline: 0s}`,
			want:        []string{"spec.components.centerPivot.statusDeadline", "must be a positive duration"},
		},
		{
			name:        "a negative deadline",
			centerPivot: `{recoveryDeadline: -5m}`,
			want:        []string{"spec.components.centerPivot.recoveryDeadline", "must be a positive duration"},
		},
		{
			name: "every duration, valid",
			centerPivot: `{checkInterval: 90m, updateTimeout: 3h, statusDeadline: 2m30s, drainDeadline: 45m,
        restartDeadline: 20m, recoveryDeadline: 1h, settleTime: 10m}`,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			obj := centerPivotSite(t, tt.centerPivot)
			assertErrors(t, v.validateCreate(obj), tt.want)
		})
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

func TestCenterPivotMaxUnavailable(t *testing.T) {
	t.Parallel()

	v := newCRDValidator(t, "unbounded-cloud.io_sites.yaml")

	invalid := []string{"spec.components.centerPivot.maxUnavailable", "must be a signed 32-bit integer or a whole percentage"}
	for _, tt := range []struct {
		value string
		want  []string
	}{
		{"-2147483649", invalid},
		{"-2147483648", nil},
		{"-1", nil},
		{"0", nil},
		{"2147483647", nil},
		{"2147483648", invalid},
		{`"0%"`, nil},
		{`"1%"`, nil},
		{`"99%"`, nil},
		{`"100%"`, nil},
		{`"101%"`, invalid},
		{`"-1%"`, invalid},
		{`"+1%"`, invalid},
		{`"01%"`, invalid},
		{`"1.5%"`, invalid},
		{`"2"`, invalid},
		{`""`, invalid},
		{`"10% "`, invalid},
		{"1.5", []string{"spec.components.centerPivot.maxUnavailable"}},
		{"true", []string{"spec.components.centerPivot.maxUnavailable"}},
	} {
		t.Run(tt.value, func(t *testing.T) {
			t.Parallel()

			for _, spec := range []string{
				`{enabled: false, maxUnavailable: ` + tt.value + `}`,
				`{enabled: true, nebraskaURL: "https://nebraska.example.com/v1/update", apps: [{name: acl, appID: app}], maxUnavailable: ` + tt.value + `}`,
			} {
				assertErrors(t, v.validateCreate(centerPivotSite(t, spec)), tt.want)
			}
		})
	}
}

// One out-of-range integer prevents typed clients from listing any Sites,
// even when the Site that contains it has centerpivot disabled.
func TestCenterPivotMaxUnavailableSiteList(t *testing.T) {
	t.Parallel()

	for _, tt := range []struct {
		value   string
		wantErr bool
	}{
		{"-2147483649", true},
		{"-2147483648", false},
		{"2147483647", false},
		{"2147483648", true},
		{`"100%"`, false},
	} {
		data := `{"items":[{}, {"spec":{"components":{"centerPivot":{"enabled":false,"maxUnavailable":` + tt.value + `}}}}]}`

		var list SiteList
		if err := json.Unmarshal([]byte(data), &list); (err != nil) != tt.wantErr {
			t.Errorf("maxUnavailable %s: decode SiteList: %v, want error: %t", tt.value, err, tt.wantErr)
		}
	}
}

func TestCenterPivotMaxUnavailableRatcheting(t *testing.T) {
	t.Parallel()

	v := newCRDValidator(t, "unbounded-cloud.io_sites.yaml")
	for _, value := range []string{`"101%"`, "2147483648"} {
		t.Run(value, func(t *testing.T) {
			t.Parallel()

			stored := centerPivotSite(t, `{maxUnavailable: `+value+`}`)
			v.admit(stored)
			updated := runtime.DeepCopyJSON(stored)
			setField(t, updated, "15m", "spec", "components", "centerPivot", "checkInterval")
			assertErrors(t, v.validateUpdate(updated, stored), nil)

			setField(t, updated, "102%", "spec", "components", "centerPivot", "maxUnavailable")
			assertErrors(t, v.validateUpdate(updated, stored), []string{"spec.components.centerPivot.maxUnavailable"})

			setField(t, updated, "10%", "spec", "components", "centerPivot", "maxUnavailable")
			assertErrors(t, v.validateUpdate(updated, stored), nil)
		})
	}
}
