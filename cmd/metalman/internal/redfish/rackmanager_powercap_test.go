// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package redfish

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

type rackPowerFixture struct {
	slot                    string
	state                   string
	alertActive             bool
	bmcForceThrottleActive  bool
	deactivateActionKey     string
	activateTarget          string
	deactivateTarget        string
	powerShelvesStatus      int
	shelfHealth             string
	shelfConditions         []string
	meterAlertActive        bool
	meterDatacenterThrottle bool
	meterForceThrottle      bool
	stateAfterDeactivate    string
}

func defaultRackPowerFixture(slot string) rackPowerFixture {
	return rackPowerFixture{
		slot:                 slot,
		state:                "Disabled",
		deactivateActionKey:  "#PowerLimit.Dectivate",
		activateTarget:       "/" + slot + rackChassisPowerPath + "/Actions/PowerLimit.Activate",
		deactivateTarget:     "/" + slot + rackChassisPowerPath + "/Actions/PowerLimit.Deactivate",
		powerShelvesStatus:   http.StatusOK,
		shelfHealth:          "OK",
		stateAfterDeactivate: "Disabled",
	}
}

func (f rackPowerFixture) powerBody(state string) string {
	actions := map[string]any{}
	if f.activateTarget != "" {
		actions["#PowerLimit.Activate"] = map[string]string{"target": f.activateTarget}
	}

	if f.deactivateActionKey != "" && f.deactivateTarget != "" {
		actions[f.deactivateActionKey] = map[string]string{"target": f.deactivateTarget}
	}

	doc := map[string]any{
		"Id": "Power",
		"PowerControl": []map[string]any{{
			"PowerLimit": map[string]int{"LimitInWatts": 65535},
			"Status":     map[string]string{"State": state},
			"Oem": map[string]any{
				"Vendor": map[string]any{
					"AlertActive":            f.alertActive,
					"BmcForceThrottleActive": f.bmcForceThrottleActive,
					"Actions":                actions,
				},
			},
		}},
	}

	data, _ := json.Marshal(doc)

	return string(data)
}

func (f rackPowerFixture) shelfBody() string {
	conditions := make([]map[string]string, 0, len(f.shelfConditions))
	for _, msg := range f.shelfConditions {
		conditions = append(conditions, map[string]string{"Message": msg})
	}

	doc := map[string]any{
		"Id": "1",
		"Status": map[string]any{
			"State":      "Enabled",
			"Health":     f.shelfHealth,
			"Conditions": conditions,
		},
		"Oem": map[string]any{
			"Vendor": map[string]any{
				"PowerMeter": map[string]string{
					"@odata.id": rackPowerShelvesPath + "/1/Oem/Vendor/PowerMeter",
				},
			},
		},
	}

	data, _ := json.Marshal(doc)

	return string(data)
}

func (f rackPowerFixture) meterBody() string {
	doc := map[string]any{
		"AlertActive":              f.meterAlertActive,
		"DatacenterThrottleActive": f.meterDatacenterThrottle,
		"ForceThrottleActive":      f.meterForceThrottle,
	}

	data, _ := json.Marshal(doc)

	return string(data)
}

func TestRackManagerClearPowerCapSuccess(t *testing.T) {
	for _, tc := range []struct {
		name          string
		limitWatts    int
		wantPatched   int
		deactivateKey string
	}{
		{"defaultLimitTypoKey", 0, DefaultPowerCapLimitWatts, "#PowerLimit.Dectivate"},
		{"customLimitStandardKey", 4000, 4000, "#PowerLimit.Deactivate"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := defaultRackPowerFixture("7")
			f.deactivateActionKey = tc.deactivateKey

			var (
				mu          sync.Mutex
				requests    []string
				patchedWatt int
				active      bool
			)

			srv := rackServer(t, func(w http.ResponseWriter, r *http.Request) {
				mu.Lock()

				requests = append(requests, r.Method+" "+r.URL.Path)
				mu.Unlock()

				switch {
				case r.Method == http.MethodGet && r.URL.Path == "/7"+rackChassisPowerPath:
					mu.Lock()

					state := f.state
					if active {
						state = "Enabled"
					}
					mu.Unlock()

					_, _ = w.Write([]byte(f.powerBody(state)))
				case r.Method == http.MethodPatch && r.URL.Path == "/7"+rackChassisPowerPath:
					var body struct {
						PowerControl []struct {
							PowerLimit struct {
								LimitInWatts int `json:"LimitInWatts"`
							} `json:"PowerLimit"`
						} `json:"PowerControl"`
					}
					assert.NoError(t, json.NewDecoder(r.Body).Decode(&body))
					require.Len(t, body.PowerControl, 1)
					mu.Lock()
					patchedWatt = body.PowerControl[0].PowerLimit.LimitInWatts
					mu.Unlock()

					_, _ = w.Write([]byte(completionBody("Success", "", true)))
				case r.Method == http.MethodPost && r.URL.Path == "/7"+rackChassisPowerPath+"/Actions/PowerLimit.Activate":
					mu.Lock()
					active = true
					mu.Unlock()

					_, _ = w.Write([]byte(completionBody("Success", "", true)))
				case r.Method == http.MethodPost && r.URL.Path == "/7"+rackChassisPowerPath+"/Actions/PowerLimit.Deactivate":
					mu.Lock()
					active = false
					f.state = f.stateAfterDeactivate
					mu.Unlock()

					_, _ = w.Write([]byte(completionBody("Success", "", true)))
				case r.Method == http.MethodGet && r.URL.Path == rackPowerShelvesPath:
					_, _ = w.Write([]byte(`{"Members":[{"@odata.id":"/redfish/v1/PowerEquipment/PowerShelves/1"}]}`))
				case r.Method == http.MethodGet && r.URL.Path == rackPowerShelvesPath+"/1":
					_, _ = w.Write([]byte(f.shelfBody()))
				case r.Method == http.MethodGet && r.URL.Path == rackPowerShelvesPath+"/1/Oem/Vendor/PowerMeter":
					_, _ = w.Write([]byte(f.meterBody()))
				default:
					t.Errorf("unexpected request %s %s", r.Method, r.URL.Path)
					w.WriteHeader(http.StatusNotFound)
				}
			})

			c := dialRack(t, srv, "7")
			c.rack.powerCapDwell = 0

			require.NoError(t, c.ClearPowerCap(t.Context(), tc.limitWatts))
			require.Equal(t, tc.wantPatched, patchedWatt)
			require.Equal(t, []string{
				"GET /7" + rackChassisPowerPath,
				"GET " + rackPowerShelvesPath,
				"GET " + rackPowerShelvesPath + "/1",
				"GET " + rackPowerShelvesPath + "/1/Oem/Vendor/PowerMeter",
				"PATCH /7" + rackChassisPowerPath,
				"POST /7" + rackChassisPowerPath + "/Actions/PowerLimit.Activate",
				"POST /7" + rackChassisPowerPath + "/Actions/PowerLimit.Deactivate",
				"GET /7" + rackChassisPowerPath,
			}, requests)
		})
	}
}

func TestRackManagerClearPowerCapWithoutPowerShelves(t *testing.T) {
	for _, status := range []int{http.StatusNotFound, http.StatusNotImplemented} {
		t.Run(fmt.Sprint(status), func(t *testing.T) {
			f := defaultRackPowerFixture("7")

			var mutates atomic.Int32

			srv := rackServer(t, func(w http.ResponseWriter, r *http.Request) {
				switch {
				case r.Method == http.MethodGet && r.URL.Path == "/7"+rackChassisPowerPath:
					_, _ = w.Write([]byte(f.powerBody("Disabled")))
				case r.Method == http.MethodGet && r.URL.Path == rackPowerShelvesPath:
					w.WriteHeader(status)
				case r.Method == http.MethodPatch || r.Method == http.MethodPost:
					mutates.Add(1)

					_, _ = w.Write([]byte(completionBody("Success", "", true)))
				default:
					t.Errorf("unexpected request %s %s", r.Method, r.URL.Path)
				}
			})

			c := dialRack(t, srv, "7")
			c.rack.powerCapDwell = 0

			require.NoError(t, c.ClearPowerCap(t.Context(), 0))
			require.Equal(t, int32(3), mutates.Load())
		})
	}
}

func TestRackManagerClearPowerCapRefused(t *testing.T) {
	for _, tc := range []struct {
		name   string
		mutate func(*rackPowerFixture)
		want   string
	}{
		{
			name:   "slotEnabled",
			mutate: func(f *rackPowerFixture) { f.state = "Enabled" },
			want:   `power limit state is "Enabled"`,
		},
		{
			name:   "slotEmptyState",
			mutate: func(f *rackPowerFixture) { f.state = "" },
			want:   `power limit state is ""`,
		},
		{
			name:   "slotAlertActive",
			mutate: func(f *rackPowerFixture) { f.alertActive = true },
			want:   "power alert is active",
		},
		{
			name:   "slotBmcForceThrottle",
			mutate: func(f *rackPowerFixture) { f.bmcForceThrottleActive = true },
			want:   "BMC force throttle is active",
		},
		{
			name:   "shelfWarning",
			mutate: func(f *rackPowerFixture) { f.shelfHealth = "Warning" },
			want:   `power shelf 1 health is "Warning"`,
		},
		{
			name:   "shelfCritical",
			mutate: func(f *rackPowerFixture) { f.shelfHealth = "Critical" },
			want:   `power shelf 1 health is "Critical"`,
		},
		{
			name:   "shelfActiveConditions",
			mutate: func(f *rackPowerFixture) { f.shelfConditions = []string{"PSU fault"} },
			want:   "power shelf 1 has 1 active condition(s)",
		},
		{
			name:   "meterAlertActive",
			mutate: func(f *rackPowerFixture) { f.meterAlertActive = true },
			want:   "power meter alert is active",
		},
		{
			name:   "meterDatacenterThrottle",
			mutate: func(f *rackPowerFixture) { f.meterDatacenterThrottle = true },
			want:   "datacenter throttle is active",
		},
		{
			name:   "meterForceThrottle",
			mutate: func(f *rackPowerFixture) { f.meterForceThrottle = true },
			want:   "force throttle is active",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := defaultRackPowerFixture("7")
			tc.mutate(&f)

			var mutates atomic.Int32

			srv := rackServer(t, func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodGet {
					mutates.Add(1)
					w.WriteHeader(http.StatusInternalServerError)

					return
				}

				switch r.URL.Path {
				case "/7" + rackChassisPowerPath:
					_, _ = w.Write([]byte(f.powerBody(f.state)))
				case rackPowerShelvesPath:
					_, _ = w.Write([]byte(`{"Members":[{"@odata.id":"/redfish/v1/PowerEquipment/PowerShelves/1"}]}`))
				case rackPowerShelvesPath + "/1":
					_, _ = w.Write([]byte(f.shelfBody()))
				case rackPowerShelvesPath + "/1/Oem/Vendor/PowerMeter":
					_, _ = w.Write([]byte(f.meterBody()))
				default:
					t.Errorf("unexpected GET %s", r.URL.Path)
					w.WriteHeader(http.StatusNotFound)
				}
			})

			c := dialRack(t, srv, "7")
			c.rack.powerCapDwell = 0

			err := c.ClearPowerCap(t.Context(), 0)
			require.ErrorIs(t, err, ErrPowerCapRefused)
			require.ErrorContains(t, err, tc.want)
			require.Zero(t, mutates.Load(), "refused clear must never send mutating requests")
		})
	}
}

func TestRackManagerClearPowerCapUnsupported(t *testing.T) {
	t.Run("standardBMC", func(t *testing.T) {
		srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			t.Errorf("unexpected request %s %s", r.Method, r.URL.Path)
		}))
		defer srv.Close()

		c := &Client{session: &bmcSession{httpClient: srv.Client(), baseURL: srv.URL}, deviceID: "1"}
		require.ErrorIs(t, c.ClearPowerCap(t.Context(), 0), ErrUnsupported)
	})

	for _, tc := range []struct {
		name   string
		status int
		body   string
	}{
		{"powerNotFound", http.StatusNotFound, ""},
		{"powerNotImplemented", http.StatusNotImplemented, ""},
		{"noPowerControl", http.StatusOK, `{"PowerControl":[]}`},
		{"noOemActions", http.StatusOK, `{"PowerControl":[{"Status":{"State":"Disabled"}}]}`},
		{"crossSlotTarget", http.StatusOK, func() string {
			f := defaultRackPowerFixture("7")
			f.activateTarget = "/8" + rackChassisPowerPath + "/Actions/PowerLimit.Activate"

			return f.powerBody("Disabled")
		}()},
		{"missingDeactivate", http.StatusOK, func() string {
			f := defaultRackPowerFixture("7")
			f.deactivateTarget = ""

			return f.powerBody("Disabled")
		}()},
	} {
		t.Run(tc.name, func(t *testing.T) {
			srv := rackServer(t, func(w http.ResponseWriter, r *http.Request) {
				assert.Equal(t, http.MethodGet, r.Method)
				assert.Equal(t, "/7"+rackChassisPowerPath, r.URL.Path)
				w.WriteHeader(tc.status)
				_, _ = w.Write([]byte(tc.body))
			})

			c := dialRack(t, srv, "7")
			c.rack.powerCapDwell = 0

			require.ErrorIs(t, c.ClearPowerCap(t.Context(), 0), ErrUnsupported)
		})
	}
}

func TestRackManagerClearPowerCapValidationAndErrors(t *testing.T) {
	t.Run("invalidLimitWatts", func(t *testing.T) {
		srv := rackServer(t, func(w http.ResponseWriter, r *http.Request) {
			t.Errorf("unexpected request %s %s", r.Method, r.URL.Path)
		})

		c := dialRack(t, srv, "7")
		for _, invalid := range []int{-1, MaxPowerCapLimitWatts + 1, 65535} {
			err := c.ClearPowerCap(t.Context(), invalid)
			require.Error(t, err)
			require.NotErrorIs(t, err, ErrUnsupported)
			require.NotErrorIs(t, err, ErrPowerCapRefused)
		}
	})

	t.Run("powerShelvesServerErrorFailsClosed", func(t *testing.T) {
		f := defaultRackPowerFixture("7")

		var mutates atomic.Int32

		srv := rackServer(t, func(w http.ResponseWriter, r *http.Request) {
			if r.Method != http.MethodGet {
				mutates.Add(1)
				return
			}

			if r.URL.Path == "/7"+rackChassisPowerPath {
				_, _ = w.Write([]byte(f.powerBody("Disabled")))
				return
			}

			w.WriteHeader(http.StatusInternalServerError)
		})

		c := dialRack(t, srv, "7")
		c.rack.powerCapDwell = 0

		err := c.ClearPowerCap(t.Context(), 0)
		require.Error(t, err)
		require.ErrorContains(t, err, "reading rack power shelves")
		require.Zero(t, mutates.Load())
	})

	t.Run("remainsEnabledAfterDeactivate", func(t *testing.T) {
		f := defaultRackPowerFixture("7")

		var getCount atomic.Int32

		srv := rackServer(t, func(w http.ResponseWriter, r *http.Request) {
			switch {
			case r.Method == http.MethodGet && r.URL.Path == "/7"+rackChassisPowerPath:
				if getCount.Add(1) == 1 {
					_, _ = w.Write([]byte(f.powerBody("Disabled")))
				} else {
					_, _ = w.Write([]byte(f.powerBody("Enabled")))
				}
			case r.Method == http.MethodGet && r.URL.Path == rackPowerShelvesPath:
				w.WriteHeader(http.StatusNotFound)
			default:
				_, _ = w.Write([]byte(completionBody("Success", "", true)))
			}
		})

		c := dialRack(t, srv, "7")
		c.rack.powerCapDwell = 0

		err := c.ClearPowerCap(t.Context(), 0)
		require.Error(t, err)
		require.ErrorContains(t, err, `remained "Enabled" after deactivation`)
	})

	t.Run("deactivatesOnCancelDuringDwell", func(t *testing.T) {
		f := defaultRackPowerFixture("7")

		var deactivated atomic.Bool

		ctx, cancel := context.WithCancel(t.Context())

		srv := rackServer(t, func(w http.ResponseWriter, r *http.Request) {
			switch {
			case r.Method == http.MethodGet && r.URL.Path == "/7"+rackChassisPowerPath:
				_, _ = w.Write([]byte(f.powerBody("Disabled")))
			case r.Method == http.MethodGet && r.URL.Path == rackPowerShelvesPath:
				w.WriteHeader(http.StatusNotFound)
			case r.Method == http.MethodPost && r.URL.Path == "/7"+rackChassisPowerPath+"/Actions/PowerLimit.Activate":
				_, _ = w.Write([]byte(completionBody("Success", "", true)))

				time.AfterFunc(20*time.Millisecond, cancel)
			case r.Method == http.MethodPost && r.URL.Path == "/7"+rackChassisPowerPath+"/Actions/PowerLimit.Deactivate":
				deactivated.Store(true)

				_, _ = w.Write([]byte(completionBody("Success", "", true)))
			default:
				_, _ = w.Write([]byte(completionBody("Success", "", true)))
			}
		})

		c := dialRack(t, srv, "7")
		c.rack.powerCapDwell = 5 * time.Second

		err := c.ClearPowerCap(ctx, 0)
		require.ErrorIs(t, err, context.Canceled)
		require.True(t, deactivated.Load(), "cancel during dwell must still deactivate the static power limit")
	})

	t.Run("neverPowersOnSlotWhenUnavailable", func(t *testing.T) {
		var powerOnCalls atomic.Int32

		srv := rackServer(t, func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == rackPowerOnPath {
				powerOnCalls.Add(1)
				w.WriteHeader(http.StatusNoContent)

				return
			}

			w.WriteHeader(http.StatusInternalServerError)
			_, _ = w.Write([]byte(completionBody("Failure", "Failed to query system IPMI interface.", true)))
		})

		c := dialRack(t, srv, "7")
		c.rack.powerCapDwell = 0

		err := c.ClearPowerCap(t.Context(), 0)
		require.Error(t, err)
		require.Zero(t, powerOnCalls.Load(), "clearing power cap must never restore AC power")
	})
}
