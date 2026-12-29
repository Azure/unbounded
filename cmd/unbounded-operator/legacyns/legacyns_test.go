// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package legacyns

import "testing"

func TestIs(t *testing.T) {
	for ns, want := range map[string]bool{
		"unbounded-kube":   true,
		"unbounded-net":    true,
		"unbounded-system": false,
		"default":          false,
		"":                 false,
	} {
		if got := Is(ns); got != want {
			t.Errorf("Is(%q) = %v, want %v", ns, got, want)
		}
	}
}
