// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

//go:build !linux

package registryauth

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// Node stacks run only on Linux. Elsewhere the agent reads and writes host
// paths directly, refusing links on a strict path.

func (p nodePath) check() error {
	if !p.strict {
		return nil
	}

	current := p.base

	for _, part := range strings.Split(p.rel, "/") {
		current = filepath.Join(current, part)

		info, err := os.Lstat(current)
		if os.IsNotExist(err) {
			return nil
		}

		if err != nil {
			return err
		}

		if info.Mode()&os.ModeSymlink != 0 {
			return fmt.Errorf("refusing symlink at %s in registry-auth path %s", current, p.inNode)
		}
	}

	return nil
}

func readNodeFile(p nodePath) ([]byte, error) {
	if err := p.check(); err != nil {
		return nil, err
	}

	return os.ReadFile(p.hostPath())
}

func openNodeFile(p nodePath) (*os.File, error) {
	if err := p.check(); err != nil {
		return nil, err
	}

	return os.Open(p.hostPath())
}

func readNodeDir(p nodePath) ([]os.DirEntry, error) {
	if err := p.check(); err != nil {
		return nil, err
	}

	return os.ReadDir(p.hostPath())
}

func writeNodeFile(p nodePath, content []byte, perm os.FileMode) (bool, error) {
	if err := p.check(); err != nil {
		return false, err
	}

	existing, err := os.ReadFile(p.hostPath())
	if err == nil && string(existing) == string(content) {
		return false, nil
	}

	if err := os.MkdirAll(filepath.Dir(p.hostPath()), 0o755); err != nil {
		return false, err
	}

	tmp, err := os.CreateTemp(filepath.Dir(p.hostPath()), ".registry-auth-*")
	if err != nil {
		return false, err
	}

	defer os.Remove(tmp.Name()) //nolint:errcheck // best-effort cleanup

	if _, err := tmp.Write(content); err != nil {
		tmp.Close() //nolint:errcheck // best-effort cleanup

		return false, err
	}

	if err := tmp.Chmod(perm); err != nil {
		tmp.Close() //nolint:errcheck // best-effort cleanup

		return false, err
	}

	if err := tmp.Close(); err != nil {
		return false, err
	}

	return true, os.Rename(tmp.Name(), p.hostPath())
}

func removeNodeFile(p nodePath) error {
	if err := p.check(); err != nil {
		return err
	}

	return os.Remove(p.hostPath())
}
