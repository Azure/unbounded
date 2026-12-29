// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package registryauth

import (
	"path"
	"path/filepath"
	"strings"

	"github.com/Azure/unbounded/pkg/agent/isolation"
)

// The agent runs on the host and writes into a running node stack, whose
// processes can create symbolic links in its filesystem. Every read, write and
// removal under a node-stack root therefore resolves its path inside the host
// directory the root maps it to, so no link can lead it outside.

// nodePath is an in-node path split into the host directory its resolution is
// confined to and the path below that directory.
type nodePath struct {
	inNode string
	base   string
	rel    string
	// strict refuses every symbolic link on the path, not only those leading
	// outside the root.
	strict bool
}

// confine splits inNode at its deepest mapping point in root. A NodeRoot can
// map an in-node directory to another host directory, as the container root
// does for its host mounts, so resolution is confined to the host directory of
// the deepest in-node ancestor whose mapping the rest of the path follows.
func confine(root isolation.NodeRoot, inNode string, strict bool) nodePath {
	clean := path.Clean("/" + inNode)
	want := root.Path(clean)
	parts := strings.Split(strings.TrimPrefix(clean, "/"), "/")

	for i := 0; i < len(parts); i++ {
		ancestor := "/" + strings.Join(parts[:i], "/")
		rel := strings.Join(parts[i:], "/")

		if filepath.Join(root.Path(ancestor), rel) == want {
			return nodePath{inNode: clean, base: root.Path(ancestor), rel: rel, strict: strict}
		}
	}

	return nodePath{inNode: clean, base: filepath.Dir(want), rel: filepath.Base(want), strict: strict}
}

// hostPath is where the agent sees the path when nothing on it is a link.
func (p nodePath) hostPath() string {
	return filepath.Join(p.base, p.rel)
}
