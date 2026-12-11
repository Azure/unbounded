// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"log/slog"
	"sync/atomic"

	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
)

type layerHandoffLogs struct {
	logger      *slog.Logger
	layers      map[string]*layerHandoff
	hasFullBlob func(context.Context, digest.Digest) (bool, error)
}

type layerHandoff struct {
	advertised atomic.Bool
	served     atomic.Bool
}

func newLayerHandoffLogs(digests []string, logger *slog.Logger) *layerHandoffLogs {
	layers := make(map[string]*layerHandoff, len(digests))
	for _, d := range digests {
		layers[d] = &layerHandoff{}
	}

	return &layerHandoffLogs{logger: logger, layers: layers}
}

func (h *layerHandoffLogs) provided(ctx context.Context, d digest.Digest) {
	layer := h.layers[d.String()]
	if layer == nil || layer.advertised.Load() {
		return
	}

	// With the range cache enabled, a successful publication alone may
	// describe a partial copy rather than a complete layer.
	if h.hasFullBlob != nil {
		full, err := h.hasFullBlob(ctx, d)
		if err != nil {
			h.logger.Warn("could not verify advertised layer for handoff log", "digest", d.String(), "err", err)
			return
		}

		if !full {
			return
		}
	}

	if layer.advertised.CompareAndSwap(false, true) {
		h.logger.Info("layer_advertised", "digest", d.String())
	}
}

func (h *layerHandoffLogs) firstWrite(d digest.Digest) func() {
	layer := h.layers[d.String()]
	if layer == nil || layer.served.Load() {
		return nil
	}

	return func() {
		if layer.served.CompareAndSwap(false, true) {
			h.logger.Info("layer_first_served", "digest", d.String())
		}
	}
}
