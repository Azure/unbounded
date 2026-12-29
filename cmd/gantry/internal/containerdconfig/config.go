// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package containerdconfig manages the containerd configuration that routes CRI
// image unpacking through the Gantry proxy snapshotter.
//
// The configuration has two parts. A persistent drop-in in containerd's conf.d
// directory only imports a pattern under /run. The activation, which registers
// the proxy snapshotter and selects it for CRI, is written where that pattern
// matches. /run is empty at every boot, and containerd skips an import pattern
// that matches nothing, so containerd never starts routing through a
// snapshotter that is not running yet. The snapshotter runs in a pod, whose
// sandbox containerd would otherwise have to unpack through the snapshotter
// itself. After a boot, containerd starts with its previous snapshotter, the
// snapshotter's pod starts, and Apply writes the activation again.
package containerdconfig

import (
	"bytes"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"github.com/pelletier/go-toml/v2"
)

const importPattern = "/etc/containerd/conf.d/*.toml"

const DefaultSnapshotterRoot = "/var/lib/gantry/snapshotter"

type Result struct {
	Changed   bool
	Preserved bool
}

type Manager struct {
	ConfigPath string
	// DropInPath is the persistent drop-in in containerd's conf.d directory. It
	// only imports ActivationImport.
	DropInPath string
	// ActivationPath is where the activation is written, as this process sees
	// the host.
	ActivationPath string
	// ActivationImport is the host path pattern that DropInPath imports and
	// ActivationPath matches. It must be under /run, which is empty at every
	// boot.
	ActivationImport string
	StateDir         string
	Address          string
	SnapshotterName  string
	SnapshotterRoot  string
}

func (m Manager) Apply() (Result, error) {
	if err := m.validate(); err != nil {
		return Result{}, err
	}

	if err := os.MkdirAll(m.StateDir, 0o700); err != nil {
		return Result{}, fmt.Errorf("containerd config: create state directory: %w", err)
	}

	currentConfig, err := os.ReadFile(m.ConfigPath)
	if err != nil {
		return Result{}, fmt.Errorf("containerd config: read main config: %w", err)
	}

	currentDropIn, dropInExists, err := readOptional(m.DropInPath)
	if err != nil {
		return Result{}, err
	}

	_, managedStateExists, err := readOptional(m.statePath("managed"))
	if err != nil {
		return Result{}, err
	}

	managedConfig, managedConfigExists, err := readOptional(m.statePath("managed-config.toml"))
	if err != nil {
		return Result{}, err
	}

	managedDropIn, managedDropInExists, err := readOptional(m.statePath("managed-drop-in.toml"))
	if err != nil {
		return Result{}, err
	}

	if managedStateExists && (!managedConfigExists || !managedDropInExists) {
		return Result{}, errors.New("containerd config: incomplete managed state")
	}

	if managedStateExists && (!bytes.Equal(currentConfig, managedConfig) || !dropInExists || !bytes.Equal(currentDropIn, managedDropIn)) {
		return Result{Preserved: true}, errors.New("containerd config: managed files changed concurrently")
	}

	desiredConfig, err := ensureImport(currentConfig)
	if err != nil {
		return Result{}, err
	}

	desiredDropIn, err := marshalImportDropIn(currentConfig, m.ActivationImport)
	if err != nil {
		return Result{}, err
	}

	desiredActivation, err := marshalDropIn(currentConfig, m.Address, m.SnapshotterName, m.SnapshotterRoot)
	if err != nil {
		return Result{}, err
	}

	if managedStateExists && bytes.Equal(currentConfig, desiredConfig) && bytes.Equal(currentDropIn, desiredDropIn) {
		// The persistent files are current. Every boot clears the activation,
		// so it may still have to be written again.
		return m.activate(desiredActivation)
	}

	originalConfig, originalConfigExists, err := readOptional(m.statePath("original-config.toml"))
	if err != nil {
		return Result{}, err
	}

	if !originalConfigExists {
		if err := atomicWrite(m.statePath("original-config.toml"), currentConfig, 0o600); err != nil {
			return Result{}, err
		}

		if dropInExists {
			if err := atomicWrite(m.statePath("original-drop-in.toml"), currentDropIn, 0o600); err != nil {
				return Result{}, err
			}
		} else if err := atomicWrite(m.statePath("original-drop-in-absent"), nil, 0o600); err != nil {
			return Result{}, err
		}
	} else if !managedStateExists {
		originalDesired, err := ensureImport(originalConfig)
		if err != nil {
			return Result{}, err
		}

		if !bytes.Equal(currentConfig, originalConfig) && !bytes.Equal(currentConfig, originalDesired) {
			return Result{Preserved: true}, errors.New("containerd config: main config changed during incomplete apply")
		}

		originalDropIn, originalDropInExists, err := readOptional(m.statePath("original-drop-in.toml"))
		if err != nil {
			return Result{}, err
		}

		_, originalAbsentExists, err := readOptional(m.statePath("original-drop-in-absent"))
		if err != nil {
			return Result{}, err
		}

		if !originalDropInExists && !originalAbsentExists {
			if dropInExists {
				if err := atomicWrite(m.statePath("original-drop-in.toml"), currentDropIn, 0o600); err != nil {
					return Result{}, err
				}

				originalDropIn = currentDropIn
				originalDropInExists = true
			} else if err := atomicWrite(m.statePath("original-drop-in-absent"), nil, 0o600); err != nil {
				return Result{}, err
			}
		}

		if dropInExists && !bytes.Equal(currentDropIn, desiredDropIn) && (!originalDropInExists || !bytes.Equal(currentDropIn, originalDropIn)) {
			return Result{Preserved: true}, errors.New("containerd config: drop-in changed during incomplete apply")
		}
	}

	if err := atomicWrite(m.ConfigPath, desiredConfig, 0o644); err != nil {
		return Result{}, fmt.Errorf("containerd config: write main config: %w", err)
	}

	if err := atomicWrite(m.DropInPath, desiredDropIn, 0o644); err != nil {
		return Result{}, fmt.Errorf("containerd config: write drop-in: %w", err)
	}

	if err := atomicWrite(m.statePath("managed-config.toml"), desiredConfig, 0o600); err != nil {
		return Result{}, err
	}

	if err := atomicWrite(m.statePath("managed-drop-in.toml"), desiredDropIn, 0o600); err != nil {
		return Result{}, err
	}

	if err := atomicWrite(m.statePath("managed"), nil, 0o600); err != nil {
		return Result{}, err
	}

	// The activation is written last, once the persistent files and the state
	// that restores them are recorded.
	activated, err := m.activate(desiredActivation)
	if err != nil {
		return Result{}, err
	}

	return Result{Changed: activated.Changed || !bytes.Equal(currentConfig, desiredConfig) || !dropInExists || !bytes.Equal(currentDropIn, desiredDropIn)}, nil
}

// activate writes the activation unless it already holds desired.
func (m Manager) activate(desired []byte) (Result, error) {
	current, exists, err := readOptional(m.ActivationPath)
	if err != nil {
		return Result{}, err
	}

	if exists && bytes.Equal(current, desired) {
		return Result{}, nil
	}

	if err := atomicWrite(m.ActivationPath, desired, 0o644); err != nil {
		return Result{}, fmt.Errorf("containerd config: write activation: %w", err)
	}

	return Result{Changed: true}, nil
}

// deactivate removes the activation, reporting whether it existed.
func (m Manager) deactivate() (bool, error) {
	err := os.Remove(m.ActivationPath)
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}

	if err != nil {
		return false, fmt.Errorf("containerd config: remove activation: %w", err)
	}

	return true, nil
}

// Deactivate removes the activation so that containerd, once restarted, no
// longer selects the snapshotter. It keeps the persistent files and the state
// that restores them, so Apply only has to write the activation again.
func (m Manager) Deactivate() (Result, error) {
	if err := m.validate(); err != nil {
		return Result{}, err
	}

	removed, err := m.deactivate()
	if err != nil {
		return Result{}, err
	}

	return Result{Changed: removed}, nil
}

func (m Manager) Restore() (Result, error) {
	if err := m.validate(); err != nil {
		return Result{}, err
	}

	// The snapshotter is stopping. Once containerd restarts it must not route
	// through the snapshotter, even when a conflict below keeps the persistent
	// files as they are.
	deactivated, err := m.deactivate()
	if err != nil {
		return Result{}, err
	}

	_, managedStateExists, err := readOptional(m.statePath("managed"))
	if err != nil {
		return Result{}, err
	}

	if !managedStateExists {
		if _, originalExists, originalErr := readOptional(m.statePath("original-config.toml")); originalErr != nil {
			return Result{}, originalErr
		} else if originalExists {
			return Result{}, errors.New("containerd config: apply did not complete")
		}

		return Result{Changed: deactivated}, nil
	}

	managedConfig, managedConfigExists, err := readOptional(m.statePath("managed-config.toml"))
	if err != nil || !managedConfigExists {
		return Result{}, errors.New("containerd config: incomplete managed state")
	}

	managedDropIn, managedDropInExists, err := readOptional(m.statePath("managed-drop-in.toml"))
	if err != nil {
		return Result{}, err
	}

	if !managedDropInExists {
		return Result{}, errors.New("containerd config: incomplete managed state")
	}

	currentConfig, err := os.ReadFile(m.ConfigPath)
	if err != nil {
		return Result{}, err
	}

	currentDropIn, dropInExists, err := readOptional(m.DropInPath)
	if err != nil {
		return Result{}, err
	}

	if !bytes.Equal(currentConfig, managedConfig) || !dropInExists || !bytes.Equal(currentDropIn, managedDropIn) {
		return Result{Preserved: true}, errors.New("containerd config: managed files changed concurrently")
	}

	originalConfig, err := os.ReadFile(m.statePath("original-config.toml"))
	if err != nil {
		return Result{}, fmt.Errorf("containerd config: read original config: %w", err)
	}

	if err := atomicWrite(m.ConfigPath, originalConfig, 0o644); err != nil {
		return Result{}, err
	}

	if originalDropIn, exists, err := readOptional(m.statePath("original-drop-in.toml")); err != nil {
		return Result{}, err
	} else if exists {
		if err := atomicWrite(m.DropInPath, originalDropIn, 0o644); err != nil {
			return Result{}, err
		}
	} else if _, absentErr := os.Stat(m.statePath("original-drop-in-absent")); absentErr == nil {
		if err := os.Remove(m.DropInPath); err != nil && !errors.Is(err, os.ErrNotExist) {
			return Result{}, err
		}
	} else {
		return Result{}, errors.New("containerd config: original drop-in state is missing")
	}

	for _, name := range []string{
		"original-config.toml",
		"original-drop-in.toml",
		"original-drop-in-absent",
		"managed-config.toml",
		"managed-drop-in.toml",
		"managed",
	} {
		if err := os.Remove(m.statePath(name)); err != nil && !errors.Is(err, os.ErrNotExist) {
			return Result{}, err
		}
	}

	return Result{Changed: true}, nil
}

func (m Manager) validate() error {
	if m.ConfigPath == "" || m.DropInPath == "" || m.ActivationPath == "" || m.StateDir == "" || !filepath.IsAbs(m.Address) || m.SnapshotterName == "" {
		return errors.New("containerd config: config, drop-in, activation, state, snapshotter name, and absolute socket address are required")
	}

	if m.SnapshotterRoot != "" && !filepath.IsAbs(m.SnapshotterRoot) {
		return errors.New("containerd config: snapshotter root must be an absolute host path")
	}

	// A pattern, unlike a path, lets containerd start when nothing matches, and
	// /run keeps the activation from outliving the boot it was written in.
	pattern := m.ActivationImport
	if filepath.Clean(pattern) != pattern || !strings.HasPrefix(pattern, "/run/") || !strings.Contains(filepath.Base(pattern), "*") {
		return errors.New("containerd config: activation import must be a clean file name pattern under /run")
	}

	if matched, err := filepath.Match(filepath.Base(pattern), filepath.Base(m.ActivationPath)); err != nil || !matched ||
		!strings.HasSuffix(filepath.Dir(m.ActivationPath), filepath.Dir(pattern)) {
		return errors.New("containerd config: activation import must match the activation path")
	}

	return nil
}

func (m Manager) statePath(name string) string { return filepath.Join(m.StateDir, name) }

func ensureImport(data []byte) ([]byte, error) {
	var document map[string]any
	if err := toml.Unmarshal(data, &document); err != nil {
		return nil, fmt.Errorf("containerd config: parse main config: %w", err)
	}

	imports, err := stringSlice(document["imports"])
	if err != nil {
		return nil, err
	}

	for _, current := range imports {
		if current == importPattern {
			return data, nil
		}
	}

	document["imports"] = append(imports, importPattern)

	updated, err := toml.Marshal(document)
	if err != nil {
		return nil, fmt.Errorf("containerd config: encode main config: %w", err)
	}

	return updated, nil
}

func stringSlice(value any) ([]string, error) {
	if value == nil {
		return nil, nil
	}

	switch typed := value.(type) {
	case []string:
		return append([]string(nil), typed...), nil
	case []any:
		result := make([]string, 0, len(typed))
		for _, item := range typed {
			text, ok := item.(string)
			if !ok {
				return nil, errors.New("containerd config: imports contains a non-string value")
			}

			result = append(result, text)
		}

		return result, nil
	default:
		return nil, errors.New("containerd config: imports is not an array")
	}
}

// marshalImportDropIn renders the persistent drop-in, which only imports the
// activation pattern.
func marshalImportDropIn(config []byte, pattern string) ([]byte, error) {
	var source struct {
		Version int `toml:"version"`
	}
	if err := toml.Unmarshal(config, &source); err != nil {
		return nil, fmt.Errorf("containerd config: parse version: %w", err)
	}

	data, err := toml.Marshal(map[string]any{"version": source.Version, "imports": []string{pattern}})
	if err != nil {
		return nil, fmt.Errorf("containerd config: encode drop-in: %w", err)
	}

	return data, nil
}

// marshalDropIn renders the activation, which registers the proxy snapshotter
// and selects it for CRI image unpacking.
func marshalDropIn(config []byte, address, snapshotterName, snapshotterRoot string) ([]byte, error) {
	if snapshotterRoot == "" {
		snapshotterRoot = DefaultSnapshotterRoot
	}

	var source struct {
		Version int            `toml:"version"`
		Plugins map[string]any `toml:"plugins"`
	}
	if err := toml.Unmarshal(config, &source); err != nil {
		return nil, fmt.Errorf("containerd config: parse version: %w", err)
	}

	// Containerd 2.x migrates legacy version = 2 configs into version = 3/4.
	// Always set snapshotter on io.containerd.cri.v1.images: because this table
	// is already present for use_local_image_pull, containerd 2.3's v2->v4
	// migration does not copy snapshotter from io.containerd.grpc.v1.cri and
	// would silently fall back to overlayfs. Keep the legacy table when the
	// source config is version < 3 without cri.v1.images so older runtimes still
	// select the snapshotter.
	images := map[string]any{
		"snapshotter":                  snapshotterName,
		"disable_snapshot_annotations": false,
		"use_local_image_pull":         true,
	}
	plugins := map[string]any{"io.containerd.cri.v1.images": images}

	_, hasCRIImagesPlugin := source.Plugins["io.containerd.cri.v1.images"]
	if !hasCRIImagesPlugin && source.Version < 3 {
		plugins["io.containerd.grpc.v1.cri"] = map[string]any{
			"containerd": map[string]any{
				"snapshotter":                  snapshotterName,
				"disable_snapshot_annotations": false,
			},
		}
	}

	document := map[string]any{
		"version": source.Version,
		"proxy_plugins": map[string]any{
			snapshotterName: map[string]any{
				"type":    "snapshot",
				"address": address,
				"exports": map[string]string{"root": snapshotterRoot},
			},
		},
		"plugins": plugins,
	}

	data, err := toml.Marshal(document)
	if err != nil {
		return nil, fmt.Errorf("containerd config: encode drop-in: %w", err)
	}

	return data, nil
}

func readOptional(path string) ([]byte, bool, error) {
	data, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) {
		return nil, false, nil
	}

	if err != nil {
		return nil, false, fmt.Errorf("containerd config: read %s: %w", path, err)
	}

	return data, true, nil
}

func atomicWrite(path string, data []byte, mode os.FileMode) error {
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return err
	}

	temporary, err := os.CreateTemp(filepath.Dir(path), ".gantry-config-*")
	if err != nil {
		return err
	}

	temporaryPath := temporary.Name()
	defer func() { _ = os.Remove(temporaryPath) }() //nolint:errcheck // rename removes the path on success

	if err := temporary.Chmod(mode); err != nil {
		_ = temporary.Close() //nolint:errcheck // chmod error is the actionable failure
		return err
	}

	if _, err := temporary.Write(data); err != nil {
		_ = temporary.Close() //nolint:errcheck // write error is the actionable failure
		return err
	}

	if err := temporary.Sync(); err != nil {
		_ = temporary.Close() //nolint:errcheck // sync error is the actionable failure
		return err
	}

	if err := temporary.Close(); err != nil {
		return err
	}

	return os.Rename(temporaryPath, path)
}
