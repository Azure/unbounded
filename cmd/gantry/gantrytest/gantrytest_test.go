// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package gantrytest

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
	"github.com/Azure/unbounded/cmd/gantry/internal/racer"
	"github.com/Azure/unbounded/pkg/racersdk"
	"github.com/Azure/unbounded/pkg/racersdk/racersdktest"
)

func TestMirrorServesBlobThroughRacer(t *testing.T) {
	content := []byte("gantrytest blob")
	sum := sha256.Sum256(content)
	blobDigest := "sha256:" + hex.EncodeToString(sum[:])

	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/v2/":
			w.WriteHeader(http.StatusOK)
		case "/v2/repo/blobs/" + blobDigest:
			w.Header().Set("Docker-Content-Digest", blobDigest)
			http.ServeContent(w, r, "", time.Time{}, bytes.NewReader(content))
		default:
			http.NotFound(w, r)
		}
	}))
	t.Cleanup(upstream.Close)

	for _, tc := range []struct {
		name string
		opts MirrorOptions
	}{
		{name: "defaults"},
		{name: "no retries", opts: MirrorOptions{NoRetries: true}},
		{name: "write timeout", opts: MirrorOptions{WriteTimeout: time.Minute}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r, err := NewRacer("gantry", Upstream{Name: "registry.example", Endpoint: upstream.URL})
			require.NoError(t, err)

			mirror := httptest.NewServer(r.Mirror(racersdktest.NewClient(t, r.Origin()), tc.opts))
			t.Cleanup(mirror.Close)

			resp, err := http.Get(mirror.URL + "/v2/repo/blobs/" + blobDigest + "?ns=registry.example")
			require.NoError(t, err)

			defer func() { require.NoError(t, resp.Body.Close()) }()

			body, err := io.ReadAll(resp.Body)
			require.NoError(t, err)
			require.Equal(t, http.StatusOK, resp.StatusCode, string(body))
			require.Equal(t, content, body)
		})
	}
}

func TestNewRacerRequiresAnUpstream(t *testing.T) {
	_, err := NewRacer("gantry")
	require.Error(t, err)
}

func TestRequestsMatchGantry(t *testing.T) {
	const value = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

	d, err := digest.Parse(value)
	require.NoError(t, err)

	for _, tc := range []struct {
		name  string
		build func(registry, repository, digest string) (racersdk.Request, error)
		kind  ifaces.OriginRefKind
	}{
		{name: "blob", build: BlobRequest, kind: ifaces.KindBlob},
		{name: "manifest", build: ManifestRequest, kind: ifaces.KindManifest},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := tc.build("registry.example", "repo", value)
			require.NoError(t, err)

			want, err := racer.Request(ifaces.OriginRef{Registry: "registry.example", Repository: "repo", Digest: d, Kind: tc.kind}, "")
			require.NoError(t, err)
			require.Equal(t, want, got)
		})
	}

	_, err = BlobRequest("registry.example", "repo", "not-a-digest")
	require.Error(t, err)

	_, err = ManifestRequest("registry.example", "repo", "not-a-digest")
	require.Error(t, err)
}
