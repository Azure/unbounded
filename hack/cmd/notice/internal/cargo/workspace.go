// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cargo

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"github.com/pelletier/go-toml/v2"
)

// Workspace members use the root lock. Only explicitly declared relative members
// are read; missing declared inputs fail closed.
func workspaceVersions(root string) (map[string]string, error) {
	return workspaceVersionsAt(root, cratePath, crateName)
}

func workspaceVersionsAt(root, cratePath, crateName string) (map[string]string, error) {
	base := filepath.Join(root, cratePath)

	manifest, err := os.ReadFile(filepath.Join(base, "Cargo.toml"))
	if err != nil {
		return nil, err
	}

	var workspace struct {
		Workspace struct {
			Members []string
			Exclude []string
		}
	}
	if err := toml.Unmarshal(manifest, &workspace); err != nil {
		return nil, fmt.Errorf("parsing root Cargo.toml: %w", err)
	}

	if len(workspace.Workspace.Exclude) != 0 {
		return nil, fmt.Errorf("workspace exclude is not supported; list explicit members")
	}

	lock, err := os.ReadFile(filepath.Join(base, "Cargo.lock"))
	if err != nil {
		return nil, err
	}

	versions := map[string]string{}

	declared := map[string]bool{".": true}
	for _, member := range workspace.Workspace.Members {
		declared[filepath.Clean(member)] = true
	}

	seen := map[string]bool{}

	// Local dependencies on members of another crate root, such as a protocol
	// crate shared by two workspaces. Their direct dependencies ship in this
	// root too, at this root's locked versions.
	var shared []string

	for _, member := range append([]string{"."}, workspace.Workspace.Members...) {
		if member == "" || !filepath.IsLocal(member) || strings.ContainsAny(member, "*?[\\") {
			return nil, fmt.Errorf("workspace member %q must be an explicit local directory", member)
		}

		member = filepath.Clean(member)
		if seen[member] {
			continue
		}

		seen[member] = true
		path := filepath.Join(base, member, "Cargo.toml")

		resolved, err := filepath.EvalSymlinks(path)
		if err != nil {
			return nil, fmt.Errorf("resolving %s: %w", path, err)
		}

		resolvedBase, err := filepath.EvalSymlinks(base)
		if err != nil {
			return nil, err
		}

		relative, err := filepath.Rel(resolvedBase, resolved)
		if err != nil || !filepath.IsLocal(relative) {
			return nil, fmt.Errorf("workspace member %s escapes workspace", path)
		}

		data, err := os.ReadFile(path)
		if err != nil {
			return nil, fmt.Errorf("reading workspace member %s: %w", path, err)
		}

		var manifest struct {
			Package struct{ Name string }
		}
		if err := toml.Unmarshal(data, &manifest); err != nil {
			return nil, fmt.Errorf("parsing %s: %w", path, err)
		}

		name := manifest.Package.Name
		if name == "" {
			if member != "." {
				return nil, fmt.Errorf("missing package name in %s", path)
			}
			// Retain the original root collector's dependency-only fixture contract.
			name = crateName
		}

		direct, err := directDependencies(string(data))
		if err != nil {
			return nil, fmt.Errorf("parsing %s: %w", path, err)
		}

		// Includes development path edges for membership validation only;
		// lockedPackageVersions excludes all local paths from registry notices.
		for _, dep := range direct {
			if dep.localPath != "" {
				local := filepath.Clean(filepath.Join(member, dep.localPath))
				if filepath.IsAbs(dep.localPath) {
					return nil, fmt.Errorf("%s: local dependency %q must be a declared workspace member", path, dep.localPath)
				}

				if !declared[local] {
					ok, err := memberOfOtherRoot(root, cratePath, filepath.Join(cratePath, local))
					if err != nil {
						return nil, err
					}

					if !ok {
						return nil, fmt.Errorf("%s: local dependency %q must be a declared workspace member", path, dep.localPath)
					}

					shared = append(shared, local)
				}
			}
		}

		locked, err := lockedPackageVersions(string(lock), name, direct)
		if err != nil {
			return nil, fmt.Errorf("resolving %s in root Cargo.lock: %w", path, err)
		}

		for dependency, version := range locked {
			if previous := versions[dependency]; previous != "" && previous != version {
				return nil, fmt.Errorf("crate %s has conflicting direct versions %s and %s", dependency, previous, version)
			}

			versions[dependency] = version
		}
	}

	for _, local := range shared {
		if seen[local] {
			continue
		}

		seen[local] = true
		path := filepath.Join(base, local, "Cargo.toml")

		data, err := os.ReadFile(path)
		if err != nil {
			return nil, fmt.Errorf("reading shared crate %s: %w", path, err)
		}

		var manifest struct {
			Package struct{ Name string }
		}
		if err := toml.Unmarshal(data, &manifest); err != nil || manifest.Package.Name == "" {
			return nil, fmt.Errorf("parsing shared crate %s: missing package name", path)
		}

		direct, err := directDependencies(string(data))
		if err != nil {
			return nil, fmt.Errorf("parsing %s: %w", path, err)
		}

		for _, dep := range direct {
			if dep.localPath != "" {
				return nil, fmt.Errorf("%s: shared crate local dependency %q is not supported", path, dep.localPath)
			}
		}

		locked, err := lockedPackageVersions(string(lock), manifest.Package.Name, direct)
		if err != nil {
			return nil, fmt.Errorf("resolving %s in root Cargo.lock: %w", path, err)
		}

		for dependency, version := range locked {
			if previous := versions[dependency]; previous != "" && previous != version {
				return nil, fmt.Errorf("crate %s has conflicting direct versions %s and %s", dependency, previous, version)
			}

			versions[dependency] = version
		}
	}

	return versions, nil
}

// memberOfOtherRoot reports whether the repository path target is a declared
// workspace member of a crate root other than self.
func memberOfOtherRoot(root, self, target string) (bool, error) {
	for _, r := range crateRoots {
		if r.path == self {
			continue
		}

		manifest, err := os.ReadFile(filepath.Join(root, r.path, "Cargo.toml"))
		if os.IsNotExist(err) {
			continue
		}

		if err != nil {
			return false, err
		}

		var workspace struct {
			Workspace struct{ Members []string }
		}
		if err := toml.Unmarshal(manifest, &workspace); err != nil {
			return false, fmt.Errorf("parsing %s Cargo.toml: %w", r.path, err)
		}

		for _, member := range workspace.Workspace.Members {
			if filepath.IsLocal(member) && filepath.Join(r.path, member) == filepath.Clean(target) {
				return true, nil
			}
		}
	}

	return false, nil
}
