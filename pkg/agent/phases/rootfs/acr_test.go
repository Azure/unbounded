// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package rootfs

import (
	"log/slog"
	"os"
	"path/filepath"
	"testing"

	"github.com/stretchr/testify/require"

	"github.com/Azure/unbounded/pkg/agent/goalstates"
)

func acrProviderGoalState(t *testing.T, source *goalstates.DownloadSource) (*goalstates.RootFS, string) {
	t.Helper()

	gs := &goalstates.RootFS{
		MachineDir: t.TempDir(),
		HostArch:   "amd64",
		Downloads:  &goalstates.DownloadOverrides{ACRProvider: source},
	}

	return gs, gs.Root().Path(filepath.Join(goalstates.RegistryAuthProviderBinDir, goalstates.RegistryAuthProviderName))
}

// A binary in place without the pinned hash, such as a partial download or an
// older release, is replaced, and a download that fails verification never
// lands at the binary's path.
func TestDownloadACRProviderVerifiesBeforeInstalling(t *testing.T) {
	t.Parallel()

	mirror := t.TempDir()
	require.NoError(t, os.WriteFile(filepath.Join(mirror, "provider-amd64"), []byte("tampered"), 0o644))

	gs, target := acrProviderGoalState(t, &goalstates.DownloadSource{URL: filepath.Join(mirror, "provider-%s")})
	require.NoError(t, os.MkdirAll(filepath.Dir(target), 0o755))
	require.NoError(t, os.WriteFile(target, []byte("stale"), 0o755))

	err := DownloadACRProvider(slog.New(slog.DiscardHandler), gs).Do(t.Context())
	require.ErrorContains(t, err, "SHA256 mismatch", "a binary without the pinned hash must be downloaded again")

	data, err := os.ReadFile(target)
	require.NoError(t, err)
	require.Equal(t, "stale", string(data), "an unverified download must not replace the binary")

	entries, err := os.ReadDir(filepath.Dir(target))
	require.NoError(t, err)
	require.Len(t, entries, 1, "a failed download must not leave a staged file")
}

// A source pinned to another provider release would fail verification on
// every pass, so it is refused with the reason.
func TestDownloadACRProviderRefusesAnotherRelease(t *testing.T) {
	t.Parallel()

	gs, _ := acrProviderGoalState(t, &goalstates.DownloadSource{URL: "https://mirror.example.com/provider-%s", Version: "v1.30.0"})

	err := DownloadACRProvider(slog.New(slog.DiscardHandler), gs).Do(t.Context())
	require.ErrorContains(t, err, "provides ACR credential provider v1.30.0, but this agent verifies only")
}
