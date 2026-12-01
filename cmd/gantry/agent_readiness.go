// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"errors"
	"log/slog"
	"net/http"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/metrics"
)

// startOpsEndpoint binds the Prometheus + probe endpoints on
// c.MetricsListen and returns the *http.Server (for Shutdown) plus a
// receive-only channel that will report any listener-side error.
//
// Per /metrics for Prom, /livez for the pure liveness
// probe (always 200 while the process is up), /healthz and /readyz
// both gated by readyCheck. Kubernetes conventions vary on whether
// readiness goes through healthz or readyz; we expose all three so a
// hand-rolled probe block does not need to learn Gantry's preferences.
func startOpsEndpoint(addr string, reg *metrics.Registry, readyCheck func() (string, bool), logger *slog.Logger, progressHandler http.Handler) (*http.Server, <-chan error) {
	mux := http.NewServeMux()
	mux.Handle("/metrics", reg.Handler())

	if progressHandler != nil {
		mux.Handle("GET /v1/progress", progressHandler)
	}

	mux.HandleFunc("/livez", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("ok")) //nolint:errcheck // best-effort write
	})
	mux.HandleFunc("/healthz", func(w http.ResponseWriter, _ *http.Request) {
		if reason, ok := readyCheck(); !ok {
			http.Error(w, reason, http.StatusServiceUnavailable)
			return
		}

		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("ok")) //nolint:errcheck // best-effort write
	})
	mux.HandleFunc("/readyz", func(w http.ResponseWriter, _ *http.Request) {
		if reason, ok := readyCheck(); !ok {
			http.Error(w, reason, http.StatusServiceUnavailable)
			return
		}

		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("ready")) //nolint:errcheck // best-effort write
	})
	srv := &http.Server{
		Addr:              addr,
		Handler:           mux,
		ReadHeaderTimeout: 5 * time.Second,
	}
	errc := make(chan error, 1)

	go func() {
		err := srv.ListenAndServe()
		if !errors.Is(err, http.ErrServerClosed) {
			errc <- err
		}

		close(errc)
	}()

	logger.Info("ops endpoint listening",
		slog.String("addr", addr),
		slog.String("paths", "/metrics, /livez, /healthz, /readyz"))

	return srv, errc
}
