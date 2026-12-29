// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package containerdconfig

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"testing"

	srvconfig "github.com/containerd/containerd/v2/cmd/containerd/server/config"
	"github.com/pelletier/go-toml/v2"
)

const testActivationImport = "/run/gantry-overlaybd/containerd.d/*.toml"

// testActivationPath is where Managers in these tests write the activation for
// the host root at root.
func testActivationPath(root string) string {
	return filepath.Join(root, "run/gantry-overlaybd/containerd.d/99-gantry-overlaybd.toml")
}

func TestApplyIsIdempotentAndRestoreIsExact(t *testing.T) {
	root := t.TempDir()
	configPath := filepath.Join(root, "etc/containerd/config.toml")
	dropInPath := filepath.Join(root, "etc/containerd/conf.d/99-gantry-overlaybd.toml")
	original := []byte("version = 2\nroot = '/var/lib/containerd'\n")

	if err := os.MkdirAll(filepath.Dir(configPath), 0o755); err != nil {
		t.Fatal(err)
	}

	if err := os.WriteFile(configPath, original, 0o644); err != nil {
		t.Fatal(err)
	}

	manager := Manager{
		ConfigPath:       configPath,
		DropInPath:       dropInPath,
		ActivationPath:   testActivationPath(root),
		ActivationImport: testActivationImport,
		StateDir:         filepath.Join(root, "state"),
		Address:          "/run/gantry-overlaybd/gantry-overlaybd.sock",
		SnapshotterName:  "gantry-overlaybd",
	}

	result, err := manager.Apply()
	if err != nil || !result.Changed {
		t.Fatalf("Apply = %+v, %v", result, err)
	}

	assertManagedConfig(t, manager)

	result, err = manager.Apply()
	if err != nil || result.Changed {
		t.Fatalf("second Apply = %+v, %v", result, err)
	}

	result, err = manager.Restore()
	if err != nil || !result.Changed {
		t.Fatalf("Restore = %+v, %v", result, err)
	}

	if restored, err := os.ReadFile(configPath); err != nil || string(restored) != string(original) {
		t.Fatalf("restored config = %q, %v", restored, err)
	}

	for _, path := range []string{dropInPath, manager.ActivationPath} {
		if _, err := os.Stat(path); !os.IsNotExist(err) {
			t.Fatalf("%s remains: %v", path, err)
		}
	}
}

// A boot empties /run, which removes the activation but keeps the persistent
// files. Apply writes the activation again and reports the change, so the
// configurator restarts containerd onto the snapshotter; restore still works
// before it does.
func TestApplyActivatesAgainAfterBoot(t *testing.T) {
	root := t.TempDir()
	original := []byte("version = 2\n")

	manager := Manager{
		ConfigPath:       filepath.Join(root, "etc/containerd/config.toml"),
		DropInPath:       filepath.Join(root, "etc/containerd/conf.d/99-gantry-overlaybd.toml"),
		ActivationPath:   testActivationPath(root),
		ActivationImport: testActivationImport,
		StateDir:         filepath.Join(root, "state"),
		Address:          "/run/gantry-overlaybd/gantry-overlaybd.sock",
		SnapshotterName:  "gantry-overlaybd",
	}

	if err := os.MkdirAll(filepath.Dir(manager.ConfigPath), 0o755); err != nil {
		t.Fatal(err)
	}

	if err := os.WriteFile(manager.ConfigPath, original, 0o644); err != nil {
		t.Fatal(err)
	}

	if _, err := manager.Apply(); err != nil {
		t.Fatal(err)
	}

	persistent := readFiles(t, manager.ConfigPath, manager.DropInPath)
	activation := readFiles(t, manager.ActivationPath)

	boot := func() {
		t.Helper()

		if err := os.RemoveAll(filepath.Join(root, "run")); err != nil {
			t.Fatal(err)
		}
	}

	boot()

	result, err := manager.Apply()
	if err != nil || !result.Changed {
		t.Fatalf("Apply after boot = %+v, %v; want the activation written again", result, err)
	}

	if got := readFiles(t, manager.ActivationPath); got != activation {
		t.Fatalf("activation after boot = %q, want %q", got, activation)
	}

	if got := readFiles(t, manager.ConfigPath, manager.DropInPath); got != persistent {
		t.Fatalf("persistent files after boot = %q, want them unchanged: %q", got, persistent)
	}

	if result, err := manager.Apply(); err != nil || result.Changed {
		t.Fatalf("second Apply after boot = %+v, %v", result, err)
	}

	boot()

	if result, err := manager.Restore(); err != nil || !result.Changed {
		t.Fatalf("Restore after boot = %+v, %v", result, err)
	}

	if restored, err := os.ReadFile(manager.ConfigPath); err != nil || string(restored) != string(original) {
		t.Fatalf("restored config = %q, %v", restored, err)
	}

	if _, err := os.Stat(manager.DropInPath); !os.IsNotExist(err) {
		t.Fatalf("drop-in remains after restore: %v", err)
	}
}

// When the snapshotter stops, Deactivate removes only the activation, so the
// snapshotter's replacement container can be created with containerd's
// previous snapshotter, and Apply selects the snapshotter again afterwards.
func TestDeactivateKeepsThePersistentFiles(t *testing.T) {
	root := t.TempDir()

	manager := Manager{
		ConfigPath:       filepath.Join(root, "etc/containerd/config.toml"),
		DropInPath:       filepath.Join(root, "etc/containerd/conf.d/99-gantry-overlaybd.toml"),
		ActivationPath:   testActivationPath(root),
		ActivationImport: testActivationImport,
		StateDir:         filepath.Join(root, "state"),
		Address:          "/run/gantry-overlaybd/gantry-overlaybd.sock",
		SnapshotterName:  "gantry-overlaybd",
	}

	if err := atomicWrite(manager.ConfigPath, []byte("version = 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	if _, err := manager.Apply(); err != nil {
		t.Fatal(err)
	}

	persistent := readFiles(t, manager.ConfigPath, manager.DropInPath)

	if result, err := manager.Deactivate(); err != nil || !result.Changed {
		t.Fatalf("Deactivate = %+v, %v", result, err)
	}

	if _, err := os.Stat(manager.ActivationPath); !os.IsNotExist(err) {
		t.Fatalf("activation remains: %v", err)
	}

	if got := readFiles(t, manager.ConfigPath, manager.DropInPath); got != persistent {
		t.Fatalf("persistent files after Deactivate = %q, want %q", got, persistent)
	}

	if result, err := manager.Deactivate(); err != nil || result.Changed {
		t.Fatalf("second Deactivate = %+v, %v", result, err)
	}

	if result, err := manager.Apply(); err != nil || !result.Changed {
		t.Fatalf("Apply after Deactivate = %+v, %v; want the activation written again", result, err)
	}
}

// containerd reads the activation through the drop-in only while it exists, and
// starts without it when a boot has emptied /run, instead of routing every new
// sandbox through a snapshotter that is not running yet.
func TestContainerdLoadsActivationOnlyWhilePresent(t *testing.T) {
	root := t.TempDir()
	configPath := filepath.Join(root, "etc/containerd/config.toml")
	dropInPath := filepath.Join(root, "etc/containerd/conf.d/99-gantry-overlaybd.toml")
	activationPath := filepath.Join(root, "run/gantry-overlaybd/containerd.d/99-gantry-overlaybd.toml")
	address := "/run/gantry-overlaybd/gantry-overlaybd.sock"

	config := fmt.Appendf(nil, "version = 2\nimports = [%q]\n", filepath.Join(root, "etc/containerd/conf.d/*.toml"))

	dropIn, err := marshalImportDropIn(config, filepath.Join(root, "run/gantry-overlaybd/containerd.d/*.toml"))
	if err != nil {
		t.Fatal(err)
	}

	activation, err := marshalDropIn(config, address, "gantry-overlaybd", DefaultSnapshotterRoot)
	if err != nil {
		t.Fatal(err)
	}

	for path, data := range map[string][]byte{configPath: config, dropInPath: dropIn, activationPath: activation} {
		if err := atomicWrite(path, data, 0o644); err != nil {
			t.Fatal(err)
		}
	}

	load := func() *srvconfig.Config {
		t.Helper()

		var loaded srvconfig.Config
		if err := srvconfig.LoadConfig(context.Background(), configPath, &loaded); err != nil {
			t.Fatalf("containerd cannot load the configuration: %v", err)
		}

		return &loaded
	}

	snapshotter := func(loaded *srvconfig.Config) any {
		cri, _ := loaded.Plugins["io.containerd.grpc.v1.cri"].(map[string]any)
		containerd, _ := cri["containerd"].(map[string]any)

		return containerd["snapshotter"]
	}

	active := load()
	if plugin, ok := active.ProxyPlugins["gantry-overlaybd"]; !ok || plugin.Address != address {
		t.Fatalf("active proxy plugins = %+v, want gantry-overlaybd at %s", active.ProxyPlugins, address)
	}

	if got := snapshotter(active); got != "gantry-overlaybd" {
		t.Fatalf("active CRI snapshotter = %v, want gantry-overlaybd", got)
	}

	if err := os.RemoveAll(filepath.Join(root, "run")); err != nil {
		t.Fatal(err)
	}

	booted := load()
	if _, ok := booted.ProxyPlugins["gantry-overlaybd"]; ok {
		t.Fatal("containerd registered the snapshotter after a boot removed the activation")
	}

	if got := snapshotter(booted); got != nil {
		t.Fatalf("CRI snapshotter after boot = %v, want containerd's previous snapshotter", got)
	}
}

// Containerd 2.3 migrates version = 2 configs to version = 4 at startup. Verify
// that the migrated CRI images plugin keeps gantry-overlaybd selected across
// versions 2, 3, and 4 rather than falling back to overlayfs.
func TestContainerdMigratedConfigSelectsSnapshotter(t *testing.T) {
	for _, version := range []int{2, 3, 4} {
		t.Run(fmt.Sprintf("version-%d", version), func(t *testing.T) {
			root := t.TempDir()
			configPath := filepath.Join(root, "etc/containerd/config.toml")
			dropInPath := filepath.Join(root, "etc/containerd/conf.d/99-gantry-overlaybd.toml")
			activationPath := filepath.Join(root, "run/gantry-overlaybd/containerd.d/99-gantry-overlaybd.toml")
			address := "/run/gantry-overlaybd/gantry-overlaybd.sock"

			config := fmt.Appendf(nil, "version = %d\nimports = [%q]\n", version, filepath.Join(root, "etc/containerd/conf.d/*.toml"))

			dropIn, err := marshalImportDropIn(config, filepath.Join(root, "run/gantry-overlaybd/containerd.d/*.toml"))
			if err != nil {
				t.Fatal(err)
			}

			activation, err := marshalDropIn(config, address, "gantry-overlaybd", DefaultSnapshotterRoot)
			if err != nil {
				t.Fatal(err)
			}

			for path, data := range map[string][]byte{configPath: config, dropInPath: dropIn, activationPath: activation} {
				if err := atomicWrite(path, data, 0o644); err != nil {
					t.Fatal(err)
				}
			}

			var loaded srvconfig.Config
			if err := srvconfig.LoadConfig(context.Background(), configPath, &loaded); err != nil {
				t.Fatalf("containerd LoadConfig: %v", err)
			}

			if err := loaded.MigrateConfig(context.Background()); err != nil {
				t.Fatalf("containerd MigrateConfig: %v", err)
			}

			images, ok := loaded.Plugins["io.containerd.cri.v1.images"].(map[string]any)
			if !ok {
				t.Fatalf("migrated plugins missing io.containerd.cri.v1.images: %+v", loaded.Plugins)
			}

			if got := images["snapshotter"]; got != "gantry-overlaybd" {
				t.Fatalf("migrated CRI images snapshotter = %v, want gantry-overlaybd", got)
			}

			if got := images["use_local_image_pull"]; got != true {
				t.Fatalf("migrated CRI images use_local_image_pull = %v, want true", got)
			}

			if got := images["disable_snapshot_annotations"]; got != false {
				t.Fatalf("migrated CRI images disable_snapshot_annotations = %v, want false", got)
			}
		})
	}
}

// An activation that could outlive a boot, or that containerd could not skip
// while it is missing, would bring the deadlock back, so neither is accepted.
func TestApplyRejectsPersistentOrMismatchedActivation(t *testing.T) {
	for name, pattern := range map[string]string{
		"persistent":        "/etc/containerd/conf.d/*.toml",
		"path, not pattern": "/run/gantry-overlaybd/containerd.d/99-gantry-overlaybd.toml",
		"leaves /run":       "/run/../etc/containerd/conf.d/*.toml",
		"misses activation": "/run/gantry-overlaybd/other.d/*.toml",
	} {
		t.Run(name, func(t *testing.T) {
			root := t.TempDir()
			manager := Manager{
				ConfigPath: filepath.Join(root, "config.toml"), DropInPath: filepath.Join(root, "gantry.toml"),
				ActivationPath: testActivationPath(root), ActivationImport: pattern,
				StateDir: filepath.Join(root, "state"), Address: "/run/gantry.sock", SnapshotterName: "gantry-overlaybd",
			}

			if _, err := manager.Apply(); err == nil {
				t.Fatalf("activation import %q accepted", pattern)
			}

			if _, err := os.Stat(manager.StateDir); !os.IsNotExist(err) {
				t.Fatalf("rejected activation changed managed state: %v", err)
			}
		})
	}
}

func TestApplyUpdatesLegacyFilesystemReportingAndPreservesRestore(t *testing.T) {
	root := t.TempDir()
	configPath := filepath.Join(root, "config.toml")

	original := []byte("version = 2\n")
	if err := os.WriteFile(configPath, original, 0o600); err != nil {
		t.Fatal(err)
	}

	manager := Manager{
		ConfigPath: configPath, DropInPath: filepath.Join(root, "conf.d/gantry.toml"),
		ActivationPath: testActivationPath(root), ActivationImport: testActivationImport,
		StateDir: filepath.Join(root, "state"), Address: "/run/gantry.sock", SnapshotterName: "gantry-overlaybd",
	}
	if _, err := manager.Apply(); err != nil {
		t.Fatal(err)
	}

	// An earlier release kept the whole activation in the persistent drop-in.
	legacy := []byte("version = 2\n[proxy_plugins.gantry-overlaybd]\ntype = 'snapshot'\naddress = '/run/gantry.sock'\n")
	for _, path := range []string{manager.DropInPath, manager.statePath("managed-drop-in.toml")} {
		if err := os.WriteFile(path, legacy, 0o600); err != nil {
			t.Fatal(err)
		}
	}

	manager.SnapshotterRoot = "/mnt/image-disk/gantry"

	result, err := manager.Apply()
	if err != nil || !result.Changed {
		t.Fatalf("upgrade Apply = %+v, %v", result, err)
	}

	assertImportsActivation(t, manager)

	data, err := os.ReadFile(manager.ActivationPath)
	if err != nil {
		t.Fatal(err)
	}

	var document struct {
		ProxyPlugins map[string]struct {
			Exports map[string]string `toml:"exports"`
		} `toml:"proxy_plugins"`
	}
	if err := toml.Unmarshal(data, &document); err != nil {
		t.Fatal(err)
	}

	if got := document.ProxyPlugins["gantry-overlaybd"].Exports["root"]; got != manager.SnapshotterRoot {
		t.Fatalf("filesystem root = %q, want %q", got, manager.SnapshotterRoot)
	}

	if result, err := manager.Apply(); err != nil || result.Changed {
		t.Fatalf("second Apply = %+v, %v", result, err)
	}

	if _, err := manager.Restore(); err != nil {
		t.Fatal(err)
	}

	if data, err := os.ReadFile(configPath); err != nil || string(data) != string(original) {
		t.Fatalf("restore = %q, %v", data, err)
	}
}

func TestApplyRejectsRelativeSnapshotterRoot(t *testing.T) {
	root := t.TempDir()

	manager := Manager{
		ConfigPath: filepath.Join(root, "config.toml"), DropInPath: filepath.Join(root, "gantry.toml"),
		ActivationPath: testActivationPath(root), ActivationImport: testActivationImport,
		StateDir: filepath.Join(root, "state"), Address: "/run/gantry.sock",
		SnapshotterName: "gantry-overlaybd", SnapshotterRoot: "relative/data",
	}
	if _, err := manager.Apply(); err == nil {
		t.Fatal("relative snapshotter filesystem root accepted")
	}

	if _, err := os.Stat(manager.StateDir); !os.IsNotExist(err) {
		t.Fatalf("invalid root changed managed state: %v", err)
	}
}

func TestRestorePreservesConcurrentChanges(t *testing.T) {
	root := t.TempDir()
	configPath := filepath.Join(root, "config.toml")
	dropInPath := filepath.Join(root, "conf.d/99-gantry-overlaybd.toml")

	if err := os.WriteFile(configPath, []byte("version = 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	manager := Manager{
		ConfigPath: configPath, DropInPath: dropInPath, ActivationPath: testActivationPath(root), ActivationImport: testActivationImport,
		StateDir: filepath.Join(root, "state"), Address: "/run/adapter.sock", SnapshotterName: "gantry-overlaybd",
	}
	if _, err := manager.Apply(); err != nil {
		t.Fatal(err)
	}

	if err := os.WriteFile(dropInPath, []byte("changed = true\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	result, err := manager.Restore()
	if err == nil || !result.Preserved {
		t.Fatalf("Restore = %+v, %v", result, err)
	}

	if data, readErr := os.ReadFile(dropInPath); readErr != nil || string(data) != "changed = true\n" {
		t.Fatalf("concurrent drop-in = %q, %v", data, readErr)
	}

	// The snapshotter is stopping, so containerd must not select it again even
	// though the changed files stay.
	if _, err := os.Stat(manager.ActivationPath); !os.IsNotExist(err) {
		t.Fatalf("activation remains after restore: %v", err)
	}
}

func TestApplyRecoversInterruptedOriginalBackup(t *testing.T) {
	root := t.TempDir()
	configPath := filepath.Join(root, "config.toml")
	dropInPath := filepath.Join(root, "conf.d/99-gantry-overlaybd.toml")
	stateDir := filepath.Join(root, "state")
	originalConfig := []byte("version = 2\n")
	originalDropIn := []byte("[proxy_plugins.overlaybd]\naddress = '/run/original.sock'\n")

	if err := os.MkdirAll(stateDir, 0o700); err != nil {
		t.Fatal(err)
	}

	for path, data := range map[string][]byte{
		configPath: originalConfig,
		dropInPath: originalDropIn,
		filepath.Join(stateDir, "original-config.toml"): originalConfig,
	} {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}

		if err := os.WriteFile(path, data, 0o600); err != nil {
			t.Fatal(err)
		}
	}

	manager := Manager{
		ConfigPath: configPath, DropInPath: dropInPath, ActivationPath: testActivationPath(root), ActivationImport: testActivationImport,
		StateDir: stateDir, Address: "/run/adapter.sock", SnapshotterName: "gantry-overlaybd",
	}
	if _, err := manager.Apply(); err != nil {
		t.Fatal(err)
	}

	if _, err := manager.Restore(); err != nil {
		t.Fatal(err)
	}

	if data, err := os.ReadFile(dropInPath); err != nil || string(data) != string(originalDropIn) {
		t.Fatalf("restored drop-in = %q, %v", data, err)
	}
}

func assertManagedConfig(t *testing.T, manager Manager) {
	t.Helper()

	configData, err := os.ReadFile(manager.ConfigPath)
	if err != nil {
		t.Fatal(err)
	}

	var config struct {
		Imports []string `toml:"imports"`
		Root    string   `toml:"root"`
	}
	if err := toml.Unmarshal(configData, &config); err != nil {
		t.Fatal(err)
	}

	if len(config.Imports) != 1 || config.Imports[0] != importPattern || config.Root != "/var/lib/containerd" {
		t.Fatalf("managed config = %+v", config)
	}

	assertImportsActivation(t, manager)

	dropInData, err := os.ReadFile(manager.ActivationPath)
	if err != nil {
		t.Fatal(err)
	}

	var dropIn struct {
		Version      int `toml:"version"`
		ProxyPlugins map[string]struct {
			Type    string            `toml:"type"`
			Address string            `toml:"address"`
			Exports map[string]string `toml:"exports"`
		} `toml:"proxy_plugins"`
		Plugins map[string]struct {
			Containerd struct {
				Snapshotter string `toml:"snapshotter"`
			} `toml:"containerd"`
		} `toml:"plugins"`
	}
	if err := toml.Unmarshal(dropInData, &dropIn); err != nil {
		t.Fatal(err)
	}

	if dropIn.Version != 2 {
		t.Fatalf("managed drop-in version = %d, want 2", dropIn.Version)
	}

	plugin := dropIn.ProxyPlugins["gantry-overlaybd"]
	if plugin.Type != "snapshot" || plugin.Address != "/run/gantry-overlaybd/gantry-overlaybd.sock" ||
		plugin.Exports["root"] != DefaultSnapshotterRoot {
		t.Fatalf("managed drop-in = %+v", dropIn)
	}

	if got := dropIn.Plugins["io.containerd.grpc.v1.cri"].Containerd.Snapshotter; got != "gantry-overlaybd" {
		t.Fatalf("CRI snapshotter = %q, want gantry-overlaybd", got)
	}
}

// assertImportsActivation checks that the persistent drop-in only imports the
// activation pattern, so it is inert while /run is empty.
func assertImportsActivation(t *testing.T, manager Manager) {
	t.Helper()

	data, err := os.ReadFile(manager.DropInPath)
	if err != nil {
		t.Fatal(err)
	}

	var dropIn map[string]any
	if err := toml.Unmarshal(data, &dropIn); err != nil {
		t.Fatal(err)
	}

	imports, ok := dropIn["imports"].([]any)
	if !ok || len(imports) != 1 || imports[0] != manager.ActivationImport || len(dropIn) != 2 || dropIn["version"] == nil {
		t.Fatalf("persistent drop-in = %v, want only the version and an import of %s", dropIn, manager.ActivationImport)
	}
}

// readFiles returns the concatenated contents of paths.
func readFiles(t *testing.T, paths ...string) string {
	t.Helper()

	var contents string

	for _, path := range paths {
		data, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}

		contents += string(data)
	}

	return contents
}

func TestMarshalDropInVersion3(t *testing.T) {
	data, err := marshalDropIn([]byte("version = 3\n"), "/run/adapter.sock", "gantry-overlaybd", DefaultSnapshotterRoot)
	if err != nil {
		t.Fatal(err)
	}

	var dropIn struct {
		Version int `toml:"version"`
		Plugins map[string]struct {
			Snapshotter string `toml:"snapshotter"`
		} `toml:"plugins"`
	}
	if err := toml.Unmarshal(data, &dropIn); err != nil {
		t.Fatal(err)
	}

	if dropIn.Version != 3 {
		t.Fatalf("managed drop-in version = %d, want 3", dropIn.Version)
	}

	if got := dropIn.Plugins["io.containerd.cri.v1.images"].Snapshotter; got != "gantry-overlaybd" {
		t.Fatalf("CRI snapshotter = %q, want gantry-overlaybd", got)
	}
}

func TestMarshalDropInVersion2WithCRIImagesPlugin(t *testing.T) {
	config := []byte(`version = 2
[plugins."io.containerd.cri.v1.images"]
snapshotter = "overlaybd"
`)

	data, err := marshalDropIn(config, "/run/adapter.sock", "gantry-overlaybd", DefaultSnapshotterRoot)
	if err != nil {
		t.Fatal(err)
	}

	var dropIn struct {
		Version int `toml:"version"`
		Plugins map[string]struct {
			Snapshotter string `toml:"snapshotter"`
		} `toml:"plugins"`
	}
	if err := toml.Unmarshal(data, &dropIn); err != nil {
		t.Fatal(err)
	}

	if dropIn.Version != 2 {
		t.Fatalf("managed drop-in version = %d, want 2", dropIn.Version)
	}

	if got := dropIn.Plugins["io.containerd.cri.v1.images"].Snapshotter; got != "gantry-overlaybd" {
		t.Fatalf("CRI snapshotter = %q, want gantry-overlaybd", got)
	}
}

func TestMarshalDropInEnablesRemoteSnapshotPulls(t *testing.T) {
	for _, tc := range []struct {
		name   string
		config string
		legacy bool
	}{
		{name: "legacy", config: "version = 2\n", legacy: true},
		{name: "modern", config: "version = 3\n"},
		{name: "modern plugin in legacy config", config: "version = 2\n[plugins.'io.containerd.cri.v1.images']\nsnapshotter = 'overlayfs'\n"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			data, err := marshalDropIn([]byte(tc.config), "/run/adapter.sock", "gantry-overlaybd", "/mnt/image-disk/gantry")
			if err != nil {
				t.Fatal(err)
			}

			var dropIn struct {
				ProxyPlugins map[string]struct {
					Exports map[string]string `toml:"exports"`
				} `toml:"proxy_plugins"`
				Plugins map[string]struct {
					DisableAnnotations *bool `toml:"disable_snapshot_annotations"`
					LocalPull          *bool `toml:"use_local_image_pull"`
					Containerd         struct {
						DisableAnnotations *bool `toml:"disable_snapshot_annotations"`
					} `toml:"containerd"`
				} `toml:"plugins"`
			}
			if err := toml.Unmarshal(data, &dropIn); err != nil {
				t.Fatal(err)
			}

			if got := dropIn.ProxyPlugins["gantry-overlaybd"].Exports["root"]; got != "/mnt/image-disk/gantry" {
				t.Fatalf("image filesystem root = %q, want the actual snapshotter disk", got)
			}

			images := dropIn.Plugins["io.containerd.cri.v1.images"]
			if images.LocalPull == nil || !*images.LocalPull {
				t.Fatal("custom snapshotter must use CRI-local pulls instead of unsupported transfer unpacking")
			}

			if images.DisableAnnotations == nil || *images.DisableAnnotations {
				t.Fatal("remote snapshot annotations must be explicitly enabled")
			}

			if tc.legacy {
				disabled := dropIn.Plugins["io.containerd.grpc.v1.cri"].Containerd.DisableAnnotations
				if disabled == nil || *disabled {
					t.Fatal("legacy CRI remote snapshot annotations must be explicitly enabled")
				}
			}
		})
	}
}
