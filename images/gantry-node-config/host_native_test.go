// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package gantrynodeconfig_test

import (
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestConfiguratorSelectsContainerdRuntime(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		name       string
		native     bool
		env        []string
		configPath string
		service    string
	}{
		{name: "isolated", configPath: "/etc/containerd/config.toml", service: "containerd"},
		{name: "isolation off", native: true, configPath: "/etc/unbounded/containerd/config.toml", service: "unbounded-containerd.service"},
		{name: "explicit runtime", env: []string{"GANTRY_CONTAINERD_CONFIG=/custom/config.toml", "GANTRY_CONTAINERD_SERVICE=custom-containerd.service"}, configPath: "/custom/config.toml", service: "custom-containerd.service"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()

			fixture := newConfiguratorFixture(t)
			if tc.native {
				path := filepath.Join(fixture.hostRoot, tc.configPath)
				if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
					t.Fatal(err)
				}

				if err := os.WriteFile(path, []byte("version = 3\n"), 0o600); err != nil {
					t.Fatal(err)
				}
			}

			fixture.env = append(fixture.env, tc.env...)
			fixture.run(t, "apply", "changed")
			fixture.run(t, "restore", "changed")

			want := []string{"restart " + tc.service, "is-active --quiet " + tc.service, "restart " + tc.service, "is-active --quiet " + tc.service}
			if calls := readLines(t, fixture.systemctlLog); !slices.Equal(calls, want) {
				t.Fatalf("systemctl calls = %v, want %v", calls, want)
			}

			for _, call := range readLines(t, fixture.configToolLog) {
				if !strings.Contains(call, "--config "+fixture.hostRoot+tc.configPath+" ") {
					t.Fatalf("wrong runtime config: %s", call)
				}

				if !strings.Contains(call, "--drop-in "+fixture.hostRoot+filepath.Dir(tc.configPath)+"/conf.d/99-gantry-overlaybd.toml ") {
					t.Fatalf("wrong runtime drop-in: %s", call)
				}
			}
		})
	}
}

func TestConfiguratorPublishesHostPreparationRequest(t *testing.T) {
	t.Parallel()

	for _, stateDir := range []string{"/var/lib/gantry/snapshotter-config", "/custom-state"} {
		t.Run(stateDir, func(t *testing.T) {
			t.Parallel()
			fixture := newConfiguratorFixture(t)
			fixture.env = append(fixture.env, "HOST_STATE_DIR="+stateDir)
			fixture.run(t, "apply", "changed")
			request := filepath.Join(fixture.hostRoot, "var/lib/gantry/snapshotter-config/host-preparation-request")

			data, err := os.ReadFile(request)
			if err != nil || string(data) != "64\n" {
				t.Fatalf("host request = %q, %v", data, err)
			}

			fixture.run(t, "restore", "changed")

			if _, err := os.Stat(request); !os.IsNotExist(err) {
				t.Fatalf("host request remains after restore: %v", err)
			}
		})
	}
}

func TestConfiguratorRejectsInvalidRuntimeAndDeviceSettings(t *testing.T) {
	t.Parallel()

	for _, tc := range []struct {
		name string
		env  []string
		want string
	}{
		{name: "config without service", env: []string{"GANTRY_CONTAINERD_CONFIG=/custom/config.toml"}, want: "must be set together"},
		{name: "service without config", env: []string{"GANTRY_CONTAINERD_SERVICE=custom.service"}, want: "must be set together"},
		{name: "relative config", env: []string{"GANTRY_CONTAINERD_CONFIG=relative", "GANTRY_CONTAINERD_SERVICE=custom.service"}, want: "must be absolute"},
		{name: "invalid device count", env: []string{"GANTRY_NBD_MIN_DEVICES=invalid"}, want: "must be an integer"},
		{name: "zero device count", env: []string{"GANTRY_NBD_MIN_DEVICES=0"}, want: "between 1 and 1024"},
		{name: "excessive device count", env: []string{"GANTRY_NBD_MIN_DEVICES=1025"}, want: "between 1 and 1024"},
		{name: "overflowing device count", env: []string{"GANTRY_NBD_MIN_DEVICES=99999999999999999999999999"}, want: "between 1 and 1024"},
		{name: "missing node devices", env: []string{"TEST_NBD_COUNT=0", "GANTRY_READY_TIMEOUT_SECONDS=1"}, want: "host agent must expose NBD devices"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			fixture := newConfiguratorFixture(t)
			command := exec.Command("/bin/sh", "configure-overlaybd.sh", "apply")

			command.Env = append(fixture.env, tc.env...)

			output, err := command.CombinedOutput()
			if err == nil || !strings.Contains(string(output), tc.want) {
				t.Fatalf("error = %v, output = %s; want %q", err, output, tc.want)
			}

			if calls := readLines(t, fixture.systemctlLog); len(calls) != 0 {
				t.Fatalf("runtime changed despite invalid prerequisites: %v", calls)
			}
		})
	}
}

func TestConfiguratorDelegatesModuleLoadingToAKSFlex(t *testing.T) {
	t.Parallel()

	for _, directory := range []string{"usr/local/bin", "opt/unbounded/agent/bin"} {
		t.Run(directory, func(t *testing.T) {
			t.Parallel()
			fixture := newConfiguratorFixture(t)

			bin := filepath.Join(fixture.hostRoot, directory)
			if err := os.MkdirAll(bin, 0o755); err != nil {
				t.Fatal(err)
			}

			writeExecutable(t, bin, "aks-flex-node", "#!/bin/sh\nexit 0\n")
			fixture.run(t, "apply", "changed")

			if calls := readLines(t, fixture.modprobeLog); len(calls) != 0 {
				t.Fatalf("configurator loaded NBD instead of the host agent: %v", calls)
			}
		})
	}
}
