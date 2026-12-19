// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"math"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/util/intstr"
	"k8s.io/utils/ptr"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/rollout"
)

func TestSettingsFor(t *testing.T) {
	t.Parallel()

	settings := testPolicy("edge", nil).Settings()
	assert.Equal(t, DefaultCheckInterval, settings.CheckInterval)
	assert.Equal(t, DefaultUpdateTimeout, settings.UpdateTimeout)
	assert.Equal(t, 1, settings.Slots(10), "one slot by default")
	assert.Equal(t, []App{{Name: "acl", AppID: aclApp, DefaultTrack: "stable"}}, settings.Apps)

	site := testPolicy("edge", nil)
	site.CheckInterval = &metav1.Duration{Duration: 10 * time.Minute}
	site.MovePodsWithNoController = true
	settings = site.Settings()
	assert.Equal(t, 10*time.Minute, settings.CheckInterval)
	assert.True(t, settings.Drain.Force)
}

func TestSlots(t *testing.T) {
	t.Parallel()

	for _, tt := range []struct {
		maxUnavailable intstr.IntOrString
		managed, want  int
	}{
		{maxUnavailable: intstr.FromInt32(3), managed: 10, want: 3},
		{maxUnavailable: intstr.FromInt32(math.MaxInt32), managed: 10, want: math.MaxInt32},
		{maxUnavailable: intstr.FromInt32(math.MinInt32), managed: 10, want: 0},
		{maxUnavailable: intstr.FromInt32(-1), managed: 10, want: 0},
		{maxUnavailable: intstr.FromInt32(0), managed: 10, want: 0},
		{maxUnavailable: intstr.FromString("25%"), managed: 10, want: 2},
		{maxUnavailable: intstr.FromString("25%"), managed: 2, want: 1},
		{maxUnavailable: intstr.FromString("0%"), managed: 10, want: 0},
		{maxUnavailable: intstr.FromString("1%"), managed: 10, want: 1},
		{maxUnavailable: intstr.FromString("100%"), managed: 10, want: 10},
	} {
		settings := testPolicy("edge", &tt.maxUnavailable).Settings()
		assert.NoError(t, settings.Validate(), tt.maxUnavailable.String())
		assert.Equal(t, tt.want, settings.Slots(tt.managed), "%s of %d", tt.maxUnavailable.String(), tt.managed)
	}
}

func TestInvalidMaxUnavailable(t *testing.T) {
	t.Parallel()

	for _, value := range []string{"", "2", "-1%", "+1%", "01%", "1.5%", "101%", "10% ", "999999999999999999999%"} {
		settings := testPolicy("edge", ptr.To(intstr.FromString(value))).Settings()
		assert.ErrorContains(t, settings.Validate(), "maxUnavailable", "value %q", value)
		assert.Zero(t, settings.Slots(10), "value %q", value)
	}
}

func TestTimeLeftToFinalize(t *testing.T) {
	t.Parallel()

	settings := testPolicy("edge", nil).Settings()

	assert.True(t, settings.TimeLeftToFinalize(start, start.Add(65*time.Minute)), "15 minutes to finalize, 30 to restart, and 10 to spare")
	assert.False(t, settings.TimeLeftToFinalize(start, start.Add(66*time.Minute)))
}

func TestValidate(t *testing.T) {
	t.Parallel()

	tests := []struct {
		name    string
		change  func(*rollout.Spec)
		wantErr string
	}{
		{name: "the defaults fit", change: func(*rollout.Spec) {}},
		{
			name: "deadlines shortened to fit an hour",
			change: func(spec *rollout.Spec) {
				spec.UpdateTimeout = &metav1.Duration{Duration: time.Hour}
				spec.DrainDeadline = &metav1.Duration{Duration: 5 * time.Minute}
				spec.RestartDeadline = &metav1.Duration{Duration: 5 * time.Minute}
			},
		},
		{
			name: "an hour, with the default deadlines",
			change: func(spec *rollout.Spec) {
				spec.UpdateTimeout = &metav1.Duration{Duration: time.Hour}
			},
			wantErr: "updateTimeout 1h0m0s must fit",
		},
		{
			name: "a percentage that isn't one",
			change: func(spec *rollout.Spec) {
				spec.MaxUnavailable = ptr.To(intstr.FromString("half"))
			},
			wantErr: "maxUnavailable",
		},
		{
			name: "a Nebraska URL without a host",
			change: func(spec *rollout.Spec) {
				spec.NebraskaURL = "https:///v1/update"
			},
			wantErr: "HTTPS URL with a host",
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			site := testPolicy("edge", nil)
			tt.change(&site)

			settings := site.Settings()

			err := settings.Validate()
			if tt.wantErr == "" {
				assert.NoError(t, err)
			} else {
				assert.ErrorContains(t, err, tt.wantErr)
			}
		})
	}
}

func TestAppFor(t *testing.T) {
	t.Parallel()

	acl := App{Name: "acl", AppID: aclApp}
	nvidia := App{Name: "acl-nvidia", AppID: nvidiaApp}

	for _, tt := range []struct {
		name    string
		apps    []App
		label   string
		want    App
		wantErr bool
	}{
		{name: "the only app, without a label", apps: []App{acl}, want: acl},
		{name: "the app the label names", apps: []App{acl, nvidia}, label: "acl-nvidia", want: nvidia},
		{name: "no label, and several apps", apps: []App{acl, nvidia}, wantErr: true},
		{name: "an app the policy doesn't have", apps: []App{acl}, label: "acl-amd", wantErr: true},
	} {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()

			labels := map[string]string{}
			if tt.label != "" {
				labels[names.AppLabel] = tt.label
			}

			got, err := Settings{Apps: tt.apps}.AppFor(labels)
			if tt.wantErr {
				assert.Error(t, err)

				return
			}

			require.NoError(t, err)
			assert.Equal(t, tt.want, got)
		})
	}
}
