// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"bytes"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"

	"github.com/Azure/unbounded/cmd/gantry/internal/advertise"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces/fakes"
	"github.com/Azure/unbounded/cmd/gantry/internal/rangecache"
	"github.com/Azure/unbounded/cmd/gantry/internal/transfer"
)

func TestLayerHandoffRequiresCompleteBlobAndActualPeerWrite(t *testing.T) {
	d := advDigest(t, "layer")
	store := fakes.NewCache()

	ranges, err := rangecache.New(t.TempDir(), 0)
	if err != nil {
		t.Fatal(err)
	}

	t.Cleanup(func() { _ = ranges.Close() })

	if _, err := ranges.Put(d, 5, 0, strings.NewReader("la")); err != nil {
		t.Fatal(err)
	}

	var log bytes.Buffer

	h := newLayerHandoffLogs([]string{d.String()}, slog.New(slog.NewTextHandler(&log, nil)))
	h.hasFullBlob = store.Has
	adv := advertise.New(rangeAwareInventory{inv: stubInventory{}, open: store, cache: ranges}, fakes.NewDHT(),
		advertise.WithProvideObserver(h.provided))
	server := transfer.New(store, transfer.WithRangeSource(ranges), transfer.WithFirstWriteObserver(h.firstWrite)).Handler()
	request := func(method, path, byteRange string, want int) {
		t.Helper()

		req := httptest.NewRequest(method, "/v2/repo/"+path, nil)
		req.Header.Set(transfer.MirroredHeader, "1")
		req.Header.Set("Range", byteRange)

		resp := httptest.NewRecorder()
		server.ServeHTTP(resp, req)

		if resp.Code != want {
			t.Errorf("%s %s %s: got %d, want %d", method, path, byteRange, resp.Code, want)
		}
	}

	if err := adv.Reconcile(t.Context()); err != nil {
		t.Fatal(err)
	}

	blob := "blobs/" + d.String()
	request(http.MethodGet, blob, "bytes=0-1", http.StatusPartialContent)

	other := advDigest(t, "other")
	store.Put(other, []byte("other"))
	adv.Notify(t.Context(), other, true)
	request(http.MethodGet, "blobs/"+other.String(), "", http.StatusOK)

	if log.Len() != 0 {
		t.Fatalf("partial cache or unselected layer emitted logs: %s", &log)
	}

	store.Put(d, []byte("layer"))
	adv.Notify(t.Context(), d, true)
	adv.Notify(t.Context(), d, true)
	request(http.MethodHead, blob, "", http.StatusOK)
	request(http.MethodGet, blob, "bytes=20-30", http.StatusRequestedRangeNotSatisfiable)
	request(http.MethodGet, "manifests/"+d.String(), "", http.StatusOK)

	if strings.Count(log.String(), "msg=layer_advertised") != 1 || strings.Contains(log.String(), "layer_first_served") {
		t.Fatalf("expected only the first whole-blob announcement: %s", &log)
	}

	var wg sync.WaitGroup
	for range 8 {
		wg.Go(func() { request(http.MethodGet, blob, "bytes=1-2", http.StatusPartialContent) })
	}

	wg.Wait()
	request(http.MethodGet, blob, "", http.StatusOK)

	if strings.Count(log.String(), "msg=layer_first_served digest="+d.String()) != 1 {
		t.Fatalf("expected one first serve from the complete blob: %s", &log)
	}
}
