// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package agentbinary

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/Azure/unbounded/internal/fsutil"
)

func TestActivateHostDaemonIgnoresSystemTemp(t *testing.T) {
	const childRoot = "UNBOUNDED_ACTIVATION_TEST_ROOT"
	if root := os.Getenv(childRoot); root != "" {
		for _, scenario := range []string{"success", "verification failure", "rollback"} {
			t.Run(scenario, func(t *testing.T) {
				dir := filepath.Join(root, scenario)
				require.NoError(t, os.Mkdir(dir, 0o750))

				layout := testActivationLayout(filepath.Join(dir, "missing", "slots"))
				layout.BinaryPath = filepath.Join(dir, "legacy")
				legacy := "#!/bin/sh\nexit 0\n"
				writeExecutable(t, layout.BinaryPath, legacy)

				candidatePath := filepath.Join(dir, "candidate")
				trace := filepath.Join(dir, "executed")

				candidate := "#!/bin/sh\nprintf '%s\\n' \"$0\" >> '" + trace + "'\n[ \"$1\" = version ]\n"
				if scenario == "verification failure" {
					candidate += "exit 42\n"
				}

				writeExecutable(t, candidatePath, candidate)

				opts := ActivationOptions{
					Layout: layout, CandidatePath: candidatePath,
					LockPath: filepath.Join(dir, "activation.lock"),
				}
				service := &fakeDaemonService{}
				_, err := PreflightHostDaemonActivation(context.Background(), opts, service)
				require.NoError(t, err)
				_, err = os.Stat(filepath.Dir(layout.BluePath))
				require.ErrorIs(t, err, os.ErrNotExist)

				if scenario == "rollback" {
					service.failHealthFor = layout.GreenPath
				}

				result, err := ActivateHostDaemon(context.Background(), discardLogger(), opts, service)

				switch scenario {
				case "success":
					require.NoError(t, err)
					assert.Equal(t, layout.GreenPath, mustEvalSymlinks(t, layout.CurrentPath))
					assert.Equal(t, []string{layout.GreenPath}, service.healthTargets)
				case "verification failure":
					require.ErrorContains(t, err, "verify candidate agent binary")
					assert.Empty(t, service.prepared)
					assert.Equal(t, []byte(legacy), mustReadFile(t, layout.BinaryPath))
					_, err = os.Lstat(layout.CurrentPath)
					assert.ErrorIs(t, err, os.ErrNotExist)
				case "rollback":
					require.ErrorContains(t, err, "candidate unhealthy")
					assert.True(t, result.RolledBack)
					assert.Equal(t, layout.BluePath, mustEvalSymlinks(t, layout.CurrentPath))
					assert.Equal(t, []string{layout.GreenPath, layout.BluePath}, service.healthTargets)
				}

				executed := strings.Split(strings.TrimSpace(string(mustReadFile(t, trace))), "\n")
				snapshot := executed[0]
				assert.Equal(t, filepath.Dir(layout.BluePath), filepath.Dir(filepath.Dir(snapshot)))
				assert.Contains(t, filepath.Base(filepath.Dir(snapshot)), "host-agent-activation-")
				_, err = os.Stat(filepath.Dir(snapshot))
				assert.ErrorIs(t, err, os.ErrNotExist)
				snapshots, err := filepath.Glob(filepath.Join(filepath.Dir(layout.BluePath), "host-agent-activation-*"))
				require.NoError(t, err)
				assert.Empty(t, snapshots)
				assert.Equal(t, []byte(candidate), mustReadFile(t, candidatePath))
			})
		}

		return
	}

	root := t.TempDir()
	unusableTemp := filepath.Join(root, "not-a-directory")
	require.NoError(t, os.WriteFile(unusableTemp, nil, 0o600))

	// Only the child gets an unusable temp directory; parallel callers retain
	// their environment and all test data stays in the parent's private tree.
	cmd := exec.CommandContext(context.Background(), os.Args[0], "-test.run=^TestActivateHostDaemonIgnoresSystemTemp$", "-test.v")

	cmd.Env = append(os.Environ(), childRoot+"="+root, "TMPDIR="+unusableTemp)
	output, err := cmd.CombinedOutput()
	require.NoError(t, err, "%s", output)
	t.Logf("%s", output)
}

func TestActivationRejectsNoexecDestinationWithoutMutation(t *testing.T) {
	noexec, err := fsutil.MountedNoexec("/proc")
	if err != nil || !noexec {
		t.Skip("requires an existing noexec proc filesystem")
	}

	for _, tc := range []struct {
		name        string
		symlink     bool
		initialized bool
	}{
		{name: "initial"},
		{name: "symlink initial", symlink: true},
		{name: "existing target", initialized: true},
		{name: "symlink existing target", symlink: true, initialized: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()

			destination := "/proc"
			if tc.symlink {
				destination = filepath.Join(dir, "destination")
				require.NoError(t, os.Symlink("/proc", destination))
			}

			layout := testActivationLayout(dir)
			layout.GreenPath = filepath.Join(destination, "unbounded-activation-missing", "slots", "green")

			legacy := "#!/bin/sh\nexit 0\n"
			if tc.initialized {
				writeExecutable(t, layout.BluePath, legacy)
				require.NoError(t, os.Symlink(layout.BluePath, layout.CurrentPath))
				require.NoError(t, os.Symlink(layout.BluePath, layout.LastGoodPath))
				require.NoError(t, os.Symlink(layout.CurrentPath, layout.BinaryPath))
			} else {
				layout.BluePath = filepath.Join(destination, "unbounded-activation-missing", "slots", "blue")
				writeExecutable(t, layout.BinaryPath, legacy)
			}

			candidate := filepath.Join(dir, "candidate")
			writeExecutable(t, candidate, "#!/bin/sh\n[ \"$1\" = version ]\n")
			opts := ActivationOptions{
				Layout: layout, CandidatePath: candidate,
				LockPath: filepath.Join(dir, "activation.lock"),
			}
			service := &fakeDaemonService{}

			_, err := PreflightHostDaemonActivation(context.Background(), opts, service)
			assert.ErrorContains(t, err, "noexec")
			_, err = os.Lstat(opts.LockPath)
			require.ErrorIs(t, err, os.ErrNotExist)

			_, err = ActivateHostDaemon(context.Background(), discardLogger(), opts, service)
			require.ErrorContains(t, err, "noexec")
			assert.Empty(t, service.prepared)
			assert.Zero(t, service.restarts)
			assert.Equal(t, []byte(legacy), mustReadFile(t, layout.BinaryPath))

			if tc.initialized {
				assert.Equal(t, layout.BluePath, mustEvalSymlinks(t, layout.CurrentPath))
				assert.Equal(t, layout.BluePath, mustEvalSymlinks(t, layout.LastGoodPath))
				assert.Equal(t, []byte(legacy), mustReadFile(t, layout.BluePath))
			} else {
				for _, path := range []string{layout.BluePath, layout.CurrentPath, layout.LastGoodPath} {
					_, err := os.Lstat(path)
					assert.ErrorIs(t, err, os.ErrNotExist, path)
				}
			}

			_, err = os.Lstat(layout.GreenPath)
			assert.ErrorIs(t, err, os.ErrNotExist)
		})
	}
}
