// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package daemon

import (
	"context"
	"log/slog"
	"math/rand/v2"
	"net/http"
	"path/filepath"
	"time"

	"github.com/Azure/unbounded/pkg/agent/config"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
	"github.com/Azure/unbounded/pkg/agent/isolation"
	"github.com/Azure/unbounded/pkg/agent/isolation/container"
	"github.com/Azure/unbounded/pkg/agent/phases/nodestart"
)

const (
	gantryMirrorHealthURL          = "http://127.0.0.1:5000/v2/"
	gantryStartupPollInterval      = time.Second
	gantryStartupProbeTimeout      = 500 * time.Millisecond
	gantryStartupTimeoutJitterFrac = 0.1
)

type gantryStartupWatcher struct {
	certsDir     string
	timeout      time.Duration
	pollInterval time.Duration
	probe        func(context.Context) bool
	now          func() time.Time
	jitter       func(time.Duration) time.Duration
	log          *slog.Logger
}

// watchGantryStartupNoFallback removes the agent's temporary per-registry
// no-fallback hosts.toml files once Gantry's local mirror serves /v2/ with HTTP
// 200 or the startup timeout elapses from the earliest managed file's mtime.
func watchGantryStartupNoFallback(ctx context.Context, log *slog.Logger, active *ActiveMachine) {
	if active == nil || active.Config == nil {
		return
	}

	certsDir, err := activeCertsDir(log, active)
	if err != nil {
		log.Warn("gantry startup fallback watcher could not resolve certs.d", "error", err)
		return
	}

	timeout := goalstates.ResolveGantry(active.Config.Gantry).StartupNoFallbackTimeout
	if timeout <= 0 {
		timeout = config.DefaultGantryStartupNoFallbackTimeout
	}

	client := &http.Client{Timeout: gantryStartupProbeTimeout}
	w := &gantryStartupWatcher{
		certsDir:     certsDir,
		timeout:      timeout,
		pollInterval: gantryStartupPollInterval,
		probe: func(pCtx context.Context) bool {
			return probeGantryMirror(pCtx, client, gantryMirrorHealthURL)
		},
		now:    time.Now,
		jitter: jitterTimeout,
		log:    log,
	}

	w.run(ctx)
}

func activeCertsDir(log *slog.Logger, active *ActiveMachine) (string, error) {
	switch activeModeOf(active) {
	case isolation.ModeNone:
		return goalstates.ContainerdCertsDir, nil
	case isolation.ModeContainer:
		root, err := container.NewDefault(log).NodeRoot(active.Name)
		if err != nil {
			return "", err
		}

		return root.Path(goalstates.ContainerdCertsDir), nil
	default:
		return filepath.Join("/var/lib/machines", active.Name, goalstates.ContainerdCertsDir), nil
	}
}

func probeGantryMirror(ctx context.Context, client *http.Client, url string) bool {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return false
	}

	resp, err := client.Do(req)
	if err != nil {
		return false
	}

	_ = resp.Body.Close() //nolint:errcheck // best-effort close after reading status code

	return resp.StatusCode == http.StatusOK
}

// jitterTimeout applies +/-10% jitter so a broken Gantry does not release
// hundreds of nodes onto the upstream registry at the same second.
func jitterTimeout(d time.Duration) time.Duration {
	if d <= 0 {
		return 0
	}

	span := time.Duration(float64(d) * gantryStartupTimeoutJitterFrac)
	if span <= 0 {
		return d
	}

	offset := rand.N(2*span+1) - span //nolint:gosec // jitter, not security

	return max(d+offset, 0)
}

func (w *gantryStartupWatcher) run(ctx context.Context) {
	earliest, found, err := nodestart.ManagedGantryStartupNoFallbackModTime(w.certsDir)
	if err != nil {
		w.log.Warn("gantry startup fallback watcher failed to scan certs.d",
			"certs_dir", w.certsDir,
			"error", err)

		return
	}

	if !found {
		return
	}

	effectiveTimeout := w.timeout
	if w.jitter != nil {
		effectiveTimeout = w.jitter(w.timeout)
	}

	deadline := earliest.Add(effectiveTimeout)

	reason := w.wait(ctx, deadline)
	if reason == "" {
		return
	}

	removed, err := nodestart.RemoveGantryStartupNoFallbackHosts(w.certsDir)
	if err != nil {
		w.log.Warn("failed to restore containerd registry fallback",
			"certs_dir", w.certsDir,
			"reason", reason,
			"removed", removed,
			"error", err)

		return
	}

	if removed > 0 {
		w.log.Info("restored containerd registry fallback",
			"certs_dir", w.certsDir,
			"reason", reason,
			"removed", removed)
	}
}

func (w *gantryStartupWatcher) wait(ctx context.Context, deadline time.Time) string {
	if w.probe(ctx) {
		return "gantry_ready"
	}

	remaining := deadline.Sub(w.now())
	if remaining <= 0 {
		w.log.Warn("gantry mirror not ready before startup fallback timeout; restoring registry fallback",
			"certs_dir", w.certsDir,
			"timeout", w.timeout)

		return "timeout"
	}

	timer := time.NewTimer(remaining)
	defer timer.Stop()

	ticker := time.NewTicker(w.pollInterval)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			return ""
		case <-timer.C:
			if w.probe(ctx) {
				return "gantry_ready"
			}

			w.log.Warn("gantry mirror not ready before startup fallback timeout; restoring registry fallback",
				"certs_dir", w.certsDir,
				"timeout", w.timeout)

			return "timeout"
		case <-ticker.C:
			if w.probe(ctx) {
				return "gantry_ready"
			}
		}
	}
}
