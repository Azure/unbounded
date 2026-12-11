// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package daemon

import (
	"context"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	"github.com/Azure/unbounded/pkg/agent/phases/nodestart"
)

func writeManagedStartupHosts(t *testing.T, certsDir, registry string, modTime time.Time) string {
	t.Helper()

	path := filepath.Join(certsDir, registry, "hosts.toml")
	require.NoError(t, os.MkdirAll(filepath.Dir(path), 0o755))
	require.NoError(t, os.WriteFile(path, []byte(nodestart.GantryStartupNoFallbackManagedMarker+"\nserver = \"http://127.0.0.1:5000\"\n"), 0o644))
	require.NoError(t, os.Chtimes(path, modTime, modTime))

	return path
}

func TestGantryStartupWatcherRestoresWhenReady(t *testing.T) {
	t.Parallel()

	certsDir := t.TempDir()
	now := time.Now()
	managed := writeManagedStartupHosts(t, certsDir, "workload.azurecr.io", now)

	var calls atomic.Int32

	w := &gantryStartupWatcher{
		certsDir:     certsDir,
		timeout:      5 * time.Minute,
		pollInterval: 5 * time.Millisecond,
		probe: func(context.Context) bool {
			return calls.Add(1) >= 3
		},
		now: time.Now,
		log: slog.New(slog.NewTextHandler(io.Discard, nil)),
	}

	w.run(t.Context())

	require.NoFileExists(t, managed)
	require.GreaterOrEqual(t, calls.Load(), int32(3))
}

func TestGantryStartupWatcherRestoresOnTimeout(t *testing.T) {
	t.Parallel()

	certsDir := t.TempDir()
	managed := writeManagedStartupHosts(t, certsDir, "workload.azurecr.io", time.Now().Add(-2*time.Minute))

	w := &gantryStartupWatcher{
		certsDir:     certsDir,
		timeout:      time.Minute,
		pollInterval: 5 * time.Millisecond,
		probe:        func(context.Context) bool { return false },
		now:          time.Now,
		log:          slog.New(slog.NewTextHandler(io.Discard, nil)),
	}

	w.run(t.Context())

	require.NoFileExists(t, managed)
}

func TestGantryStartupWatcherCancelKeepsFile(t *testing.T) {
	t.Parallel()

	certsDir := t.TempDir()
	managed := writeManagedStartupHosts(t, certsDir, "workload.azurecr.io", time.Now())

	ctx, cancel := context.WithCancel(t.Context())
	cancel()

	w := &gantryStartupWatcher{
		certsDir:     certsDir,
		timeout:      5 * time.Minute,
		pollInterval: 5 * time.Millisecond,
		probe:        func(context.Context) bool { return false },
		now:          time.Now,
		log:          slog.New(slog.NewTextHandler(io.Discard, nil)),
	}

	w.run(ctx)

	require.FileExists(t, managed)
}

func TestGantryStartupWatcherNoManagedFilesIsNoop(t *testing.T) {
	t.Parallel()

	certsDir := t.TempDir()
	probed := false

	w := &gantryStartupWatcher{
		certsDir:     certsDir,
		timeout:      time.Minute,
		pollInterval: 5 * time.Millisecond,
		probe: func(context.Context) bool {
			probed = true
			return true
		},
		now: time.Now,
		log: slog.New(slog.NewTextHandler(io.Discard, nil)),
	}

	w.run(t.Context())
	require.False(t, probed)
}

func TestProbeGantryMirror(t *testing.T) {
	t.Parallel()

	var status atomic.Int32
	status.Store(http.StatusServiceUnavailable)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(int(status.Load()))
	}))
	t.Cleanup(srv.Close)

	require.False(t, probeGantryMirror(t.Context(), srv.Client(), srv.URL+"/v2/"))

	status.Store(http.StatusOK)
	require.True(t, probeGantryMirror(t.Context(), srv.Client(), srv.URL+"/v2/"))
}
