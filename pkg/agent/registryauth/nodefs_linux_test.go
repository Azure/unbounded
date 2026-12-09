// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

//go:build linux

package registryauth

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"

	"github.com/Azure/unbounded/pkg/agent/isolation"
)

// A link the node stack controls never leads a host-side read, write or
// removal outside the node's root, whether it is absolute or climbs with "..".
func TestNodeFilesStayInsideTheRoot(t *testing.T) {
	t.Parallel()

	for name, target := range map[string]func(outside string) string{
		"absolute": func(outside string) string { return outside },
		"relative": func(outside string) string { return strings.Repeat("../", 20) + strings.TrimPrefix(outside, "/") },
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			outside := t.TempDir()
			require.NoError(t, os.WriteFile(filepath.Join(outside, "victim"), []byte("host"), 0o644))

			root, err := isolation.NewDirRoot("slot1", t.TempDir())
			require.NoError(t, err)
			require.NoError(t, os.Symlink(target(outside), root.Path("/opt")))

			_, _ = writeNodeFile(confine(root, "/opt/victim", false), []byte("node"), 0o644)
			_ = removeNodeFile(confine(root, "/opt/victim", false))

			data, err := os.ReadFile(filepath.Join(outside, "victim"))
			require.NoError(t, err)
			require.Equal(t, "host", string(data), "a node-stack link must not redirect a host write")

			if read, err := readNodeFile(confine(root, "/opt/victim", false)); err == nil {
				require.NotEqual(t, "host", string(read), "a node-stack link must not redirect a host read")
			}
		})
	}
}

// Paths that a node root maps to another host directory, such as a container's
// host mounts, resolve inside that directory.
func TestConfineFollowsRootMappings(t *testing.T) {
	t.Parallel()

	mounted := t.TempDir()
	root := mappedRoot{dir: t.TempDir(), mounts: map[string]string{"/etc/kubernetes": mounted}}

	p := confine(root, "/etc/kubernetes/certs/ca.crt", true)
	require.Equal(t, mounted, p.base)
	require.Equal(t, "certs/ca.crt", p.rel)

	changed, err := writeNodeFile(p, []byte("ca"), 0o644)
	require.NoError(t, err)
	require.True(t, changed)
	require.FileExists(t, filepath.Join(mounted, "certs", "ca.crt"))

	p = confine(root, "/opt/unbounded/registry-auth/azure.json", false)
	require.Equal(t, root.dir, p.base)
	require.Equal(t, "opt/unbounded/registry-auth/azure.json", p.rel)
}

// mappedRoot maps some in-node directories to other host directories.
type mappedRoot struct {
	dir    string
	mounts map[string]string
}

func (mappedRoot) Slot() string { return "slot1" }

func (r mappedRoot) Path(inNode string) string {
	clean := filepath.Clean("/" + inNode)

	for from, to := range r.mounts {
		if clean == from || strings.HasPrefix(clean, from+"/") {
			return filepath.Join(to, strings.TrimPrefix(clean, from))
		}
	}

	return filepath.Join(r.dir, clean)
}
