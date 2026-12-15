// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package gantrynodeconfig_test

import (
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestConfiguratorAppliesAndRestoresOnChange(t *testing.T) {
	fixture := newConfiguratorFixture(t)
	fixture.run(t, "apply", "changed")

	if calls := readLines(t, fixture.systemctlLog); len(calls) != 2 || calls[0] != "restart containerd" {
		t.Fatalf("apply systemctl calls = %v", calls)
	}

	if calls := readLines(t, fixture.modprobeLog); len(calls) != 1 || calls[0] != "nbd nbds_max=1024" {
		t.Fatalf("modprobe calls = %v", calls)
	}

	fixture.run(t, "restore", "changed")

	if calls := readLines(t, fixture.systemctlLog); len(calls) != 4 || calls[2] != "restart containerd" {
		t.Fatalf("restore systemctl calls = %v", calls)
	}
}

func TestConfiguratorDoesNotRestartForUnchangedConfig(t *testing.T) {
	fixture := newConfiguratorFixture(t)
	fixture.run(t, "apply", "unchanged")

	if calls := readLines(t, fixture.systemctlLog); len(calls) != 1 || calls[0] != "is-active --quiet containerd" {
		t.Fatalf("systemctl calls = %v, want only health verification", calls)
	}
}

func TestConfiguratorPassesHostVisibleSnapshotterRoot(t *testing.T) {
	for _, root := range []string{"", "/mnt/image-disk/gantry"} {
		t.Run(root, func(t *testing.T) {
			fixture := newConfiguratorFixture(t)
			fixture.env = append(fixture.env, "GANTRY_SNAPSHOTTER_ROOT="+root)
			fixture.run(t, "apply", "unchanged")

			expected := root
			if expected == "" {
				expected = "/var/lib/gantry/snapshotter"
			}

			calls := readLines(t, fixture.configToolLog)
			if len(calls) != 1 || !strings.Contains(calls[0], "--snapshotter-root "+expected) {
				t.Fatalf("config tool must receive the host-visible data root, got %v", calls)
			}
		})
	}
}

// The tool writes the activation through the host root but imports it by the
// path containerd sees, under /run, so a boot clears it.
func TestConfiguratorKeepsActivationOnHostRun(t *testing.T) {
	fixture := newConfiguratorFixture(t)
	fixture.run(t, "apply", "unchanged")

	calls := readLines(t, fixture.configToolLog)

	want := "--activation " + fixture.hostRoot + "/run/gantry-overlaybd/containerd.d/99-gantry-overlaybd.toml " +
		"--activation-import /run/gantry-overlaybd/containerd.d/*.toml "
	if len(calls) != 1 || !strings.Contains(calls[0], want) {
		t.Fatalf("config tool calls = %v, want %q", calls, want)
	}
}

// When the snapshotter stops serving, the configurator switches containerd back
// to its previous snapshotter, retrying until containerd has restarted, so the
// kubelet can create the snapshotter's replacement container. It then applies
// again and waits for the replacement; here that never serves, so it exits,
// which is safe once containerd no longer selects the snapshotter.
func TestConfiguratorSwitchesBackWhenSnapshotterStops(t *testing.T) {
	fixture := newConfiguratorFixture(t)
	root := filepath.Dir(fixture.hostRoot)

	command := exec.Command("/bin/sh", "configure-overlaybd.sh", "apply")

	command.Env = append(fixture.env,
		"GANTRY_OVERLAYBD_ONESHOT=false",
		"GANTRY_READY_TIMEOUT_SECONDS=1",
		"TEST_CONFIG_RESULT=changed",
		"TEST_DEACTIVATED="+filepath.Join(root, "deactivated"),
		"TEST_FAIL_RESTART_ONCE="+filepath.Join(root, "fail-restart-once"),
	)

	if output, err := command.CombinedOutput(); err == nil {
		t.Fatalf("configurator kept running without a serving snapshotter: %s", output)
	}

	want := []string{
		"restart containerd", "is-active --quiet containerd", // activate
		"restart containerd",                                 // deactivate, failed
		"restart containerd", "is-active --quiet containerd", // deactivate, retried
	}
	if calls := readLines(t, fixture.systemctlLog); strings.Join(calls, "\n") != strings.Join(want, "\n") {
		t.Fatalf("systemctl calls = %q, want %q", calls, want)
	}

	calls := readLines(t, fixture.configToolLog)
	if len(calls) != 3 || !strings.HasPrefix(calls[0], "--action apply ") ||
		!strings.HasPrefix(calls[1], "--action deactivate ") || !strings.HasPrefix(calls[2], "--action deactivate ") {
		t.Fatalf("config tool calls = %v, want apply then two deactivations", calls)
	}

	for _, path := range []string{fixture.readyMarker, fixture.pendingActivation} {
		if _, err := os.Stat(path); !os.IsNotExist(err) {
			t.Fatalf("%s remains after deactivation: %v", path, err)
		}
	}
}

// A killed snapshotter leaves its socket behind. Selecting it then would hide
// every image from the kubelet, so a socket that accepts no connections is not
// ready.
func TestConfiguratorWaitsForSnapshotterConnections(t *testing.T) {
	fixture := newConfiguratorFixture(t)

	command := exec.Command("/bin/sh", "configure-overlaybd.sh", "apply")

	command.Env = append(fixture.env, "TEST_CONFIG_RESULT=changed", "TEST_PROBE_FAILS=true", "GANTRY_READY_TIMEOUT_SECONDS=1")

	if output, err := command.CombinedOutput(); err == nil || !strings.Contains(string(output), "did not become ready") {
		t.Fatalf("apply with a socket nobody serves = %v\n%s", err, output)
	}

	if calls := readLines(t, fixture.systemctlLog); len(calls) != 0 {
		t.Fatalf("systemctl calls = %v, want none before the snapshotter serves", calls)
	}
}

// Restore removes the activation before it can fail on the persistent files.
// When it fails after that, containerd still restarts so it stops selecting the
// stopping snapshotter, and the failure is still reported. A failure that left
// the activation in place restarts nothing.
func TestConfiguratorRestartsAfterFailedRestoreRemovedActivation(t *testing.T) {
	for _, tc := range []struct {
		name             string
		activationExists bool
		want             []string
	}{
		{name: "removed", want: []string{"restart containerd", "is-active --quiet containerd"}},
		{name: "kept", activationExists: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			fixture := newConfiguratorFixture(t)

			if tc.activationExists {
				activation := filepath.Join(fixture.hostRoot, "run/gantry-overlaybd/containerd.d/99-gantry-overlaybd.toml")
				if err := os.MkdirAll(filepath.Dir(activation), 0o755); err != nil {
					t.Fatal(err)
				}

				if err := os.WriteFile(activation, nil, 0o644); err != nil {
					t.Fatal(err)
				}
			}

			command := exec.Command("/bin/sh", "configure-overlaybd.sh", "restore")

			command.Env = append(fixture.env, "TEST_CONFIG_FAIL=true")
			if output, err := command.CombinedOutput(); err == nil {
				t.Fatalf("restore reported success after the config tool failed: %s", output)
			}

			if calls := readLines(t, fixture.systemctlLog); strings.Join(calls, "\n") != strings.Join(tc.want, "\n") {
				t.Fatalf("systemctl calls = %q, want %q", calls, tc.want)
			}
		})
	}
}

type configuratorFixture struct {
	env               []string
	hostRoot          string
	systemctlLog      string
	modprobeLog       string
	listener          net.Listener
	readyMarker       string
	pendingActivation string
	configToolLog     string
}

func newConfiguratorFixture(t *testing.T) configuratorFixture {
	t.Helper()

	root, err := os.MkdirTemp(os.TempDir(), "gnc-")
	if err != nil {
		t.Fatal(err)
	}

	t.Cleanup(func() {
		if err := os.RemoveAll(root); err != nil {
			t.Errorf("remove configurator fixture: %v", err)
		}
	})

	hostRoot := filepath.Join(root, "host")

	binDir := filepath.Join(root, "bin")
	for _, directory := range []string{binDir, hostRoot, filepath.Join(hostRoot, "etc", "containerd")} {
		if err := os.MkdirAll(directory, 0o755); err != nil {
			t.Fatal(err)
		}
	}

	listener, err := net.Listen("unix", filepath.Join(hostRoot, "s.sock"))
	if err != nil {
		t.Fatal(err)
	}

	t.Cleanup(func() { _ = listener.Close() })

	systemctlLog := filepath.Join(root, "systemctl.log")
	modprobeLog := filepath.Join(root, "modprobe.log")
	configToolLog := filepath.Join(root, "config-tool.log")

	writeExecutable(t, binDir, "nsenter", `#!/bin/sh
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
shift
exec "$@"
`)
	writeExecutable(t, binDir, "curl", `#!/bin/sh
[ -z "${TEST_DEACTIVATED:-}" ] || [ ! -e "$TEST_DEACTIVATED" ]
`)
	writeExecutable(t, binDir, "flock", `#!/bin/sh
case "$*" in
"-x 9"|"-u 9") exit 0 ;;
*) echo "unexpected lock arguments: $*" >&2; exit 1 ;;
esac
`)
	writeExecutable(t, binDir, "modprobe", "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TEST_MODPROBE_LOG\"\n")
	writeExecutable(t, binDir, "systemctl", `#!/bin/sh
printf '%s\n' "$*" >> "$TEST_SYSTEMCTL_LOG"
if [ "$1" = restart ] && [ -n "${TEST_FAIL_RESTART_ONCE:-}" ] && [ -e "$TEST_FAIL_RESTART_ONCE" ]; then
	rm -f "$TEST_FAIL_RESTART_ONCE"
	exit 1
fi
[ "$1" != "${TEST_FAIL_SYSTEMCTL_ACTION:-}" ]
`)
	writeExecutable(t, binDir, "sh", `#!/bin/sh
if [ "$1" = -c ]; then echo 64; exit 0; fi
exec /bin/sh "$@"
`)
	// The watch returns at once, as if the snapshotter had stopped. The first
	// deactivation marks the snapshotter as not serving and makes the next
	// containerd restart fail once.
	configTool := writeExecutable(t, binDir, "gantry-node-config", `#!/bin/sh
case "$*" in
*"--action watch"*) exit 0 ;;
*"--action probe"*)
	while [ "$1" != --socket ]; do shift; done
	[ "${TEST_PROBE_FAILS:-false}" != true ] && [ -S "$2" ]
	exit
	;;
esac
printf '%s\n' "$*" >> "$TEST_CONFIG_TOOL_LOG"
case "$*" in
*"--action deactivate"*)
	if [ -n "${TEST_DEACTIVATED:-}" ] && [ ! -e "$TEST_DEACTIVATED" ]; then
		touch "$TEST_DEACTIVATED" "$TEST_FAIL_RESTART_ONCE"
	fi
	;;
esac
[ "${TEST_CONFIG_FAIL:-false}" != true ] || exit 1
printf '%s\n' "$TEST_CONFIG_RESULT"
`)

	return configuratorFixture{
		hostRoot:          hostRoot,
		systemctlLog:      systemctlLog,
		modprobeLog:       modprobeLog,
		listener:          listener,
		readyMarker:       filepath.Join(root, "configured"),
		pendingActivation: filepath.Join(hostRoot, "var/lib/gantry/snapshotter-config/pending-activation"),
		configToolLog:     configToolLog,
		env: append(os.Environ(),
			"HOST_ROOT="+hostRoot,
			"CONFIG_TOOL="+configTool,
			"GANTRY_OVERLAYBD_ONESHOT=true",
			"GANTRY_SNAPSHOTTER_ADDRESS=/s.sock",
			"NSENTER_BIN="+filepath.Join(binDir, "nsenter"),
			"CURL_BIN="+filepath.Join(binDir, "curl"),
			"READY_MARKER="+filepath.Join(root, "configured"),
			"TEST_SYSTEMCTL_LOG="+systemctlLog,
			"TEST_MODPROBE_LOG="+modprobeLog,
			"TEST_CONFIG_TOOL_LOG="+configToolLog,
			"PATH="+binDir+":"+os.Getenv("PATH"),
		),
	}
}

func (f configuratorFixture) run(t *testing.T, action, result string) {
	t.Helper()

	command := exec.Command("/bin/sh", "configure-overlaybd.sh", action)

	command.Env = append(f.env, "TEST_CONFIG_RESULT="+result)
	if output, err := command.CombinedOutput(); err != nil {
		t.Fatalf("configure %s: %v\n%s", action, err, output)
	}
}

func writeExecutable(t *testing.T, directory, name, content string) string {
	t.Helper()

	path := filepath.Join(directory, name)
	if err := os.WriteFile(path, []byte(content), 0o755); err != nil {
		t.Fatal(err)
	}

	return path
}

func readLines(t *testing.T, path string) []string {
	t.Helper()

	data, err := os.ReadFile(path)
	if os.IsNotExist(err) {
		return nil
	}

	if err != nil {
		t.Fatal(err)
	}

	trimmed := strings.TrimSpace(string(data))
	if trimmed == "" {
		return nil
	}

	return strings.Split(trimmed, "\n")
}
