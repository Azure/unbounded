// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package metalmantest

import "testing"

func TestServePXECommand(t *testing.T) {
	cmd := ServePXECommand()
	if cmd.Name() != "serve-pxe" {
		t.Fatalf("command name = %q, want serve-pxe", cmd.Name())
	}

	for _, flag := range []string{"site", "cache-dir", "default-netboot-image"} {
		if cmd.Flags().Lookup(flag) == nil {
			t.Errorf("serve-pxe has no --%s flag", flag)
		}
	}
}
