// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package goalstates

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestHostOSImageFromOSRelease(t *testing.T) {
	for _, tt := range []struct {
		release string
		want    string
	}{
		{release: "ID=ubuntu\nVERSION_ID=24.04\nPRETTY_NAME=\"Ubuntu 24.04.4 LTS\"\n", want: "Ubuntu 24.04.4 LTS"},
		{release: "ID=azurelinux\nVERSION_ID=3.0\nPRETTY_NAME=\"Microsoft Azure Linux 3.0\"\n", want: "Microsoft Azure Linux 3.0"},
		{release: "ID=rhel\nVERSION_ID=9.9\nPRETTY_NAME=\"Red Hat Enterprise Linux 9.9 (Plow)\"\n", want: "Red Hat Enterprise Linux 9.9 (Plow)"},
		{release: "ID=ubuntu\nVERSION_ID=24.04\n"},
	} {
		path := filepath.Join(t.TempDir(), "os-release")
		require.NoError(t, os.WriteFile(path, []byte(tt.release), 0o600))
		values, err := readOSReleaseValues(path)
		require.NoError(t, err)
		require.Equal(t, tt.want, values["PRETTY_NAME"])
	}

	_, err := readOSReleaseValues(filepath.Join(t.TempDir(), "missing"))
	require.ErrorIs(t, err, os.ErrNotExist)
}
