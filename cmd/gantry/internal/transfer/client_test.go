// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package transfer

import (
	"context"
	"errors"
	"io"
	"net"
	"net/http"
	"strings"
	"testing"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/httprange"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces/fakes"
	"github.com/Azure/unbounded/cmd/gantry/internal/registryauth"
)

// startTransferOnEphemeral starts an h2c transfer server on an ephemeral
// loopback port and returns "host:port". Cleanup is registered with t.
func startTransferOnEphemeral(t *testing.T, cache ifaces.LocalContentStore) string {
	t.Helper()

	srv := New(cache)

	return startHandlerOnEphemeral(t, srv.Handler())
}

func startHandlerOnEphemeral(t *testing.T, handler http.Handler) string {
	t.Helper()

	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}

	hsrv := &http.Server{
		Handler:           handler,
		Protocols:         newPeerServerProtocols(),
		ReadHeaderTimeout: 5 * time.Second,
	}

	go func() {
		_ = hsrv.Serve(ln) //nolint:errcheck // best-effort
	}()

	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()

		_ = hsrv.Shutdown(ctx) //nolint:errcheck // best-effort
		_ = ln.Close()         //nolint:errcheck // best-effort close
	})

	return ln.Addr().String()
}

func TestHandlerServerSupportsHTTP1(t *testing.T) {
	addr := startHandlerOnEphemeral(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.ProtoMajor != 1 {
			t.Errorf("protocol major = %d, want 1", r.ProtoMajor)
		}

		w.WriteHeader(http.StatusNoContent)
	}))

	req, err := http.NewRequestWithContext(t.Context(), http.MethodGet, "http://"+addr, nil)
	if err != nil {
		t.Fatalf("create HTTP/1 request: %v", err)
	}

	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatalf("HTTP/1 request: %v", err)
	}
	defer resp.Body.Close() //nolint:errcheck // test cleanup

	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("status = %d, want %d", resp.StatusCode, http.StatusNoContent)
	}
}

func TestClientDefaultRequestTimeout(t *testing.T) {
	client := NewClient()

	if client.hc.Timeout != time.Hour {
		t.Fatalf("request timeout = %v, want 1h", client.hc.Timeout)
	}
}

func TestClientConfiguresHTTP2Transport(t *testing.T) {
	client := NewClient()

	// client.hc.Transport is the otelhttp wrapper; the h2c tuning under test
	// lives on the raw transport the client keeps a handle on.
	transport, ok := client.transport.(*http.Transport)
	if !ok {
		t.Fatalf("transport = %T, want *http.Transport", client.transport)
	}

	if transport.HTTP2.MaxReadFrameSize != peerMaxReadFrameSize {
		t.Fatalf("MaxReadFrameSize = %d, want %d", transport.HTTP2.MaxReadFrameSize, peerMaxReadFrameSize)
	}

	if transport.HTTP2.SendPingTimeout != 10*time.Second {
		t.Fatalf("SendPingTimeout = %v, want 10s", transport.HTTP2.SendPingTimeout)
	}

	if !transport.Protocols.UnencryptedHTTP2() || transport.Protocols.HTTP1() || transport.Protocols.HTTP2() {
		t.Fatalf("protocols = %s, want unencrypted HTTP/2 only", transport.Protocols)
	}
}

func TestClientForwardsDelegatedAuthorization(t *testing.T) {
	for _, authorization := range []string{
		"Bearer requester-token",
		"Basic cmVxdWVzdGVyOnNlY3JldA==",
	} {
		t.Run(strings.Fields(authorization)[0], func(t *testing.T) {
			body := []byte("peer-served bytes")
			d := mustDigest(body)

			addr := startHandlerOnEphemeral(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if got := r.Header.Get("Authorization"); got != authorization {
					t.Errorf("Authorization = %q, want %q", got, authorization)
				}

				_, _ = w.Write(body) //nolint:errcheck // best-effort write
			}))

			ctx := registryauth.WithAuthorization(context.Background(), authorization)

			rc, _, _, err := NewClient().FetchFromPeer(ctx, addr, ifaces.OriginRef{Repository: "repo", Digest: d})
			if err != nil {
				t.Fatalf("FetchFromPeer: %v", err)
			}

			_ = rc.Close() //nolint:errcheck // best-effort close
		})
	}
}

func TestClientFetchOK(t *testing.T) {
	cache := fakes.NewCache()
	body := []byte("peer-served bytes")
	d := mustDigest(body)
	cache.Put(d, body)

	addr := startTransferOnEphemeral(t, cache)
	client := NewClient(WithDialTimeout(time.Second), WithRequestTimeout(5*time.Second))

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	rc, size, contentType, err := client.FetchFromPeer(ctx, addr, ifaces.OriginRef{
		Repository: "myrepo",
		Digest:     d,
	})
	if err != nil {
		t.Fatalf("FetchFromPeer: %v", err)
	}

	defer func() { _ = rc.Close() }() //nolint:errcheck // best-effort close

	if size != int64(len(body)) {
		t.Errorf("size = %d, want %d", size, len(body))
	}

	if contentType != "application/octet-stream" {
		t.Errorf("Content-Type = %q, want application/octet-stream", contentType)
	}

	got, _ := io.ReadAll(rc)
	if string(got) != string(body) {
		t.Errorf("body mismatch: got %q, want %q", got, body)
	}
}

func TestClientHeadOK(t *testing.T) {
	cache := fakes.NewCache()
	body := []byte("peer metadata")
	d := mustDigest(body)
	cache.Put(d, body)

	addr := startTransferOnEphemeral(t, cache)
	client := NewClient(WithDialTimeout(time.Second), WithRequestTimeout(5*time.Second))

	size, contentType, err := client.HeadFromPeer(context.Background(), addr, ifaces.OriginRef{
		Repository: "myrepo",
		Digest:     d,
	})
	if err != nil {
		t.Fatalf("HeadFromPeer: %v", err)
	}

	if size != int64(len(body)) {
		t.Errorf("size = %d, want %d", size, len(body))
	}

	if contentType != "application/octet-stream" {
		t.Errorf("Content-Type = %q, want application/octet-stream", contentType)
	}
}

func TestClientFetchBusyPreservesRetryAfter(t *testing.T) {
	handler := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Retry-After", "3")
		http.Error(w, "busy", http.StatusTooManyRequests)
	})
	addr := startHandlerOnEphemeral(t, handler)

	_, _, _, err := NewClient(WithRequestTimeout(time.Second)).FetchFromPeer(context.Background(), addr, ifaces.OriginRef{
		Repository: "repo",
		Digest:     mustDigest([]byte("busy")),
	})

	var statusErr *ifaces.ErrPeerHTTPStatus
	if !errors.As(err, &statusErr) {
		t.Fatalf("error = %T %v, want ErrPeerHTTPStatus", err, err)
	}

	if statusErr.StatusCode != http.StatusTooManyRequests || statusErr.RetryAfter != 3*time.Second {
		t.Fatalf("status error = %+v, want 429 with 3s Retry-After", statusErr)
	}
}

func TestClientFetchRange(t *testing.T) {
	cache := fakes.NewCache()
	body := []byte("peer-served bytes")
	d := mustDigest(body)
	cache.Put(d, body)

	addr := startTransferOnEphemeral(t, cache)

	rc, size, _, err := NewClient().FetchFromPeer(context.Background(), addr, ifaces.OriginRef{
		Repository: "myrepo",
		Digest:     d,
		Offset:     5,
	})
	if err != nil {
		t.Fatalf("FetchFromPeer: %v", err)
	}

	defer func() { _ = rc.Close() }() //nolint:errcheck // best-effort close

	if size != int64(len(body)) {
		t.Fatalf("size = %d, want full size %d", size, len(body))
	}

	got, err := io.ReadAll(rc)
	if err != nil {
		t.Fatalf("ReadAll: %v", err)
	}

	if string(got) != string(body[5:]) {
		t.Fatalf("body = %q, want %q", got, body[5:])
	}
}

func TestClientFetchExactRange(t *testing.T) {
	cache := fakes.NewCache()
	body := []byte("peer-served bytes")
	d := mustDigest(body)
	cache.Put(d, body)

	addr := startTransferOnEphemeral(t, cache)

	rc, size, contentType, err := NewClient().FetchRangeFromPeer(
		registryauth.WithAuthorization(context.Background(), "Bearer must-not-be-forwarded"),
		addr,
		d,
		httprange.Range{Start: 5, End: 10},
	)
	if err != nil {
		t.Fatalf("FetchRangeFromPeer: %v", err)
	}
	defer func() { _ = rc.Close() }() //nolint:errcheck // best-effort close

	if size != int64(len(body)) {
		t.Fatalf("size = %d, want %d", size, len(body))
	}

	if contentType != "application/octet-stream" {
		t.Fatalf("content type = %q, want application/octet-stream", contentType)
	}

	got, err := io.ReadAll(rc)
	if err != nil {
		t.Fatal(err)
	}

	if string(got) != string(body[5:11]) {
		t.Fatalf("body = %q, want %q", got, body[5:11])
	}
}

func TestClientExactRangeDoesNotForwardAuthorization(t *testing.T) {
	d := mustDigest([]byte("range"))
	addr := startHandlerOnEphemeral(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if got := r.Header.Get("Authorization"); got != "" {
			t.Errorf("Authorization = %q, want empty", got)
		}

		w.Header().Set("Content-Range", "bytes 0-0/1")
		w.Header().Set("Content-Length", "1")
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write([]byte("x")) //nolint:errcheck // best-effort write
	}))

	ctx := registryauth.WithAuthorization(context.Background(), "Bearer requester-token")

	rc, _, _, err := NewClient().FetchRangeFromPeer(ctx, addr, d, httprange.Range{Start: 0, End: 0})
	if err != nil {
		t.Fatal(err)
	}

	_ = rc.Close() //nolint:errcheck // best-effort close
}

func TestClientRejectsInvalidExactRangeResponse(t *testing.T) {
	d := mustDigest([]byte("range"))
	addr := startHandlerOnEphemeral(t, http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Range", "bytes 1-2/10")
		w.Header().Set("Content-Length", "2")
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write([]byte("xx")) //nolint:errcheck // best-effort write
	}))

	rc, _, _, err := NewClient().FetchRangeFromPeer(
		context.Background(), addr, d, httprange.Range{Start: 2, End: 3},
	)
	if rc != nil {
		_ = rc.Close() //nolint:errcheck // best-effort close
	}

	var protocolErr *ifaces.ErrPeerProtocol
	if !errors.As(err, &protocolErr) {
		t.Fatalf("error = %T %v, want ErrPeerProtocol", err, err)
	}
}

func TestClientRejectsInvalidRangeResponse(t *testing.T) {
	body := []byte("wrong range")
	d := mustDigest(body)
	addr := startHandlerOnEphemeral(t, http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Range", "bytes 0-10/11")
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write(body) //nolint:errcheck // best-effort write
	}))

	rc, _, _, err := NewClient().FetchFromPeer(context.Background(), addr, ifaces.OriginRef{
		Repository: "myrepo",
		Digest:     d,
		Offset:     5,
	})
	if rc != nil {
		_ = rc.Close() //nolint:errcheck // best-effort close
	}

	if err == nil || !strings.Contains(err.Error(), "invalid Content-Range") {
		t.Fatalf("error = %v, want invalid Content-Range", err)
	}
}

func TestClientByteMetricsReportsPartialReadOnClose(t *testing.T) {
	body := []byte("peer-served bytes with a deliberately partial read")
	d := mustDigest(body)

	cache := fakes.NewCache()
	cache.Put(d, body)
	addr := startTransferOnEphemeral(t, cache)

	var observations []int64

	client := NewClient(
		WithDialTimeout(time.Second),
		WithRequestTimeout(5*time.Second),
		WithClientByteMetrics(func(kind string, bytes int64) {
			if kind != "layer" {
				t.Errorf("kind = %q, want layer", kind)
			}

			observations = append(observations, bytes)
		}),
	)

	rc, _, _, err := client.FetchFromPeer(context.Background(), addr, ifaces.OriginRef{
		Repository: "myrepo",
		Digest:     d,
		Kind:       ifaces.KindBlob,
	})
	if err != nil {
		t.Fatalf("FetchFromPeer: %v", err)
	}

	buf := make([]byte, 5)

	if n, err := rc.Read(buf); err != nil || n != len(buf) {
		t.Fatalf("Read = (%d, %v), want (%d, nil)", n, err, len(buf))
	}

	if err := rc.Close(); err != nil {
		t.Fatalf("Close: %v", err)
	}

	_ = rc.Close() //nolint:errcheck // verify no duplicate observation

	if len(observations) != 1 || observations[0] != int64(len(buf)) {
		t.Fatalf("observations = %v, want [%d]", observations, len(buf))
	}
}

func TestClientFetchNotFound(t *testing.T) {
	cache := fakes.NewCache()
	addr := startTransferOnEphemeral(t, cache)
	client := NewClient()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	d := digest.MustParse("sha256:" + strings.Repeat("d", 64))

	_, _, _, err := client.FetchFromPeer(ctx, addr, ifaces.OriginRef{
		Repository: "r",
		Digest:     d,
	})
	if err == nil {
		t.Fatal("expected ErrNotFound, got nil")
	}

	var enf *ifaces.ErrNotFound
	if !errors.As(err, &enf) {
		t.Errorf("error = %T %v, want *ErrNotFound", err, err)
	}
}

func TestClientFetchUnauthorizedStatus(t *testing.T) {
	addr := startHandlerOnEphemeral(t, http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusUnauthorized)
	}))

	client := NewClient()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	d := digest.MustParse("sha256:" + strings.Repeat("e", 64))

	_, _, _, err := client.FetchFromPeer(ctx, addr, ifaces.OriginRef{Repository: "r", Digest: d})
	if err == nil {
		t.Fatal("expected status error, got nil")
	}

	var statusErr *ifaces.ErrPeerHTTPStatus
	if !errors.As(err, &statusErr) {
		t.Fatalf("error = %T %v, want *ErrPeerHTTPStatus", err, err)
	}

	if statusErr.StatusCode != http.StatusUnauthorized {
		t.Fatalf("status = %d, want %d", statusErr.StatusCode, http.StatusUnauthorized)
	}
}

func TestClientManifestPath(t *testing.T) {
	cache := fakes.NewCache()
	body := []byte(`{"schemaVersion":2}`)
	d := mustDigest(body)
	cache.Put(d, body)

	addr := startTransferOnEphemeral(t, cache)
	client := NewClient()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	rc, _, _, err := client.FetchFromPeer(ctx, addr, ifaces.OriginRef{
		Repository: "r",
		Digest:     d,
		Kind:       ifaces.KindManifest,
	})
	if err != nil {
		t.Fatalf("FetchFromPeer manifest: %v", err)
	}

	defer func() { _ = rc.Close() }() //nolint:errcheck // best-effort close

	got, _ := io.ReadAll(rc)
	if string(got) != string(body) {
		t.Errorf("body mismatch: got %q, want %q", got, body)
	}
}

func TestClientDialFailure(t *testing.T) {
	client := NewClient(WithDialTimeout(200 * time.Millisecond))

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()

	d := digest.MustParse("sha256:" + strings.Repeat("a", 64))
	// Port 1 is unreachable.
	_, _, _, err := client.FetchFromPeer(ctx, "127.0.0.1:1", ifaces.OriginRef{
		Repository: "r",
		Digest:     d,
	})
	if err == nil {
		t.Fatal("expected dial error, got nil")
	}

	var enf *ifaces.ErrNotFound
	if errors.As(err, &enf) {
		t.Errorf("dial failure surfaced as ErrNotFound; should remain a transport error: %v", err)
	}
}

func TestBuildPeerURL(t *testing.T) {
	d := digest.MustParse("sha256:" + strings.Repeat("a", 64))

	cases := []struct {
		name string
		addr string
		ref  ifaces.OriginRef
		want string
		err  bool
	}{
		{
			name: "blob",
			addr: "10.0.0.1:5001",
			ref:  ifaces.OriginRef{Repository: "library/nginx", Digest: d},
			want: "http://10.0.0.1:5001/v2/library/nginx/blobs/" + d.String(),
		},
		{
			name: "manifest",
			addr: "10.0.0.1:5001",
			ref:  ifaces.OriginRef{Repository: "library/nginx", Digest: d, Kind: ifaces.KindManifest},
			want: "http://10.0.0.1:5001/v2/library/nginx/manifests/" + d.String(),
		},
		{
			name: "missing-addr",
			addr: "",
			ref:  ifaces.OriginRef{Repository: "r", Digest: d},
			err:  true,
		},
		{
			name: "missing-repo",
			addr: "10.0.0.1:5001",
			ref:  ifaces.OriginRef{Digest: d},
			want: "http://10.0.0.1:5001/v2/gantry/blobs/" + d.String(),
		},
		{
			name: "invalid-repo",
			addr: "10.0.0.1:5001",
			ref:  ifaces.OriginRef{Repository: "../../etc", Digest: d},
			err:  true,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := buildPeerURL(tc.addr, tc.ref)
			if tc.err {
				if err == nil {
					t.Errorf("expected error, got %q", got)
				}

				return
			}

			if err != nil {
				t.Errorf("unexpected error: %v", err)
				return
			}

			if got != tc.want {
				t.Errorf("got %q, want %q", got, tc.want)
			}
		})
	}
}
