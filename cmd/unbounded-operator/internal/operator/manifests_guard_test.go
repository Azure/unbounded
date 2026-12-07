// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operator

import (
	"io/fs"
	"strings"
	"testing"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	centerpivotmanifests "github.com/Azure/unbounded/deploy/centerpivot"
	gantrymanifests "github.com/Azure/unbounded/deploy/gantry"
	machinamanifests "github.com/Azure/unbounded/deploy/machina"
	netmanifests "github.com/Azure/unbounded/deploy/net"
	tokenrefreshermanifests "github.com/Azure/unbounded/deploy/token-refresher"
)

// TestEmbeddedManifestsHaveNoLatestImageTags guards that the component manifests
// the operator embeds and applies never pin an image to :latest. Operator-managed
// components must be version-matched to the operator's release; a :latest tag
// in the manifests breaks that
// invariant. This test relies on `make test` rendering the manifests first.
func TestEmbeddedManifestsHaveNoLatestImageTags(t *testing.T) {
	sets := map[string]fs.FS{
		"machina":         machinamanifests.Manifests,
		"net":             netmanifests.Manifests,
		"gantry":          gantrymanifests.Manifests,
		"token-refresher": tokenrefreshermanifests.Manifests,
		"centerpivot":     centerpivotmanifests.Manifests,
	}

	for name, manifests := range sets {
		files, err := component.YamlFiles(manifests)
		if err != nil {
			t.Fatalf("%s: list manifests: %v", name, err)
		}

		for _, file := range files {
			data, err := fs.ReadFile(manifests, file)
			if err != nil {
				t.Fatalf("%s: read %s: %v", name, file, err)
			}

			for _, line := range strings.Split(string(data), "\n") {
				trimmed := strings.TrimSpace(line)
				if !strings.HasPrefix(trimmed, "image:") {
					continue
				}

				image := strings.TrimSpace(strings.TrimPrefix(trimmed, "image:"))
				if strings.HasSuffix(image, ":latest") {
					t.Errorf("%s manifest %s pins a :latest image (%q); operator-managed components must be version-matched", name, file, image)
				}
			}
		}
	}
}
