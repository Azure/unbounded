// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package mirror_test

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/config"
	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces/fakes"
	"github.com/Azure/unbounded/cmd/gantry/internal/mirror"
	"github.com/Azure/unbounded/cmd/gantry/internal/origin"
	"github.com/Azure/unbounded/cmd/gantry/internal/transfer"
)

// headTestStack wires a full mirror with origin upstream + DHT + peer
// transfer + cold-start resolver and exposes the counters needed to
// pin the fourteenth-review HEAD short-circuit contract:
//
//	HEAD is metadata-only:
//	 - HEAD MUST NOT bump p2p_origin_pull_total (origin.Pull start).
//	 - HEAD MUST NOT consult the cold-start resolver
//	 (no please_pull RPCs from a metadata probe).
//	 - HEAD MUST NOT issue a peer body-GET (no cache warming).
//	 - HEAD MUST prefer peer metadata and issue at most one upstream HEAD.
type headTestStack struct {
	srv            *httptest.Server
	originHeadHits *int32
	originPullHits *int32
	pullStarts     *int32 // origin.WithMetrics onPullStart
	peerFetches    *int32 // mirror.WithPeerMetrics "hit"
	coldStartCalls *int32 // stub resolver invocations
	dht            *fakes.DHT
	cacheDir       *fakes.Cache
}

// fakeColdStart counts invocations. Its return value never matters for
// the HEAD tests below - the contract is "Resolve must NOT be called",
// so any error / providers value works as long as the counter trips
// only when serveDigest actually invokes it.
type fakeColdStart struct {
	calls int32
}

func (f *fakeColdStart) Resolve(_ context.Context, _ digest.Digest, _ ifaces.OriginRefKind, _, _ string, _ int64) (*mirror.ColdStartResolution, error) {
	atomic.AddInt32(&f.calls, 1)
	return &mirror.ColdStartResolution{Providers: nil, Outcome: "stub"}, nil
}

type cancelThenMetadataDialer struct {
	firstStarted chan struct{}
	calls        atomic.Int32
	size         int64
}

func (d *cancelThenMetadataDialer) HeadFromPeer(ctx context.Context, _ string, _ ifaces.OriginRef) (int64, string, error) {
	if d.calls.Add(1) == 1 {
		close(d.firstStarted)
		<-ctx.Done()

		return 0, "", ctx.Err()
	}

	return d.size, "application/octet-stream", nil
}

func (d *cancelThenMetadataDialer) FetchFromPeer(context.Context, string, ifaces.OriginRef) (io.ReadCloser, int64, string, error) {
	return nil, 0, "", fmt.Errorf("unexpected peer body fetch")
}

func newHeadTestStack(t *testing.T, originBlobs map[digest.Digest][]byte, providers map[digest.Digest][]ifaces.Provider, opts ...mirror.Option) *headTestStack {
	t.Helper()

	var originHeadHits, originPullHits int32

	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.Method {
		case http.MethodHead:
			atomic.AddInt32(&originHeadHits, 1)
		case http.MethodGet:
			atomic.AddInt32(&originPullHits, 1)
		}

		path := r.URL.Path

		var refStart int

		switch {
		case strings.Contains(path, "/blobs/"):
			refStart = strings.LastIndex(path, "/blobs/") + len("/blobs/")
		case strings.Contains(path, "/manifests/"):
			refStart = strings.LastIndex(path, "/manifests/") + len("/manifests/")
		default:
			w.WriteHeader(http.StatusNotFound)
			return
		}

		ref := path[refStart:]

		d, err := digest.Parse(ref)
		if err != nil {
			w.WriteHeader(http.StatusNotFound)
			return
		}

		body, ok := originBlobs[d]
		if !ok {
			w.WriteHeader(http.StatusNotFound)
			return
		}

		w.Header().Set("Content-Length", fmt.Sprintf("%d", len(body)))

		if r.Method == http.MethodHead {
			w.WriteHeader(http.StatusOK)
			return
		}

		_, _ = w.Write(body) //nolint:errcheck // best-effort write
	}))
	t.Cleanup(up.Close)

	cfg := &config.Config{
		UpstreamRegistries: []config.UpstreamRegistry{
			{Name: "reg.example.com", Endpoint: up.URL},
		},
	}
	c := fakes.NewCache()

	var pullStarts int32

	oc, err := origin.New(cfg,
		origin.WithMetrics(
			func(_ string) { atomic.AddInt32(&pullStarts, 1) },
			func(_, _ string) {},
		),
	)
	if err != nil {
		t.Fatal(err)
	}

	dht := fakes.NewDHT()
	for d, provs := range providers {
		dht.Inject(d, provs...)
	}

	var peerFetches int32

	client := transfer.NewClient(transfer.WithDialTimeout(time.Second), transfer.WithRequestTimeout(5*time.Second))
	cs := &fakeColdStart{}
	mirrorOpts := []mirror.Option{
		mirror.WithDiscovery(dht, client),
		mirror.WithColdStart(cs),
		mirror.WithPeerBudgets(2*time.Second, 5*time.Second, 3),
		mirror.WithPeerMetrics(
			func(outcome string) {
				if outcome == "hit" {
					atomic.AddInt32(&peerFetches, 1)
				}
			},
			nil,
		),
	}
	mirrorOpts = append(mirrorOpts, opts...)
	m := mirror.New(cfg, c, oc, mirrorOpts...)
	srv := httptest.NewServer(m.Handler())
	t.Cleanup(srv.Close)

	return &headTestStack{
		srv:            srv,
		originHeadHits: &originHeadHits,
		originPullHits: &originPullHits,
		pullStarts:     &pullStarts,
		peerFetches:    &peerFetches,
		coldStartCalls: &cs.calls,
		dht:            dht,
		cacheDir:       c,
	}
}

// TestMirror_HEAD_CacheMiss_DHTEmpty_DoesNotConsultColdStart pins the
// reviewer's primary fourteenth-review case: HEAD on a cache miss with
// the DHT empty MUST NOT consult the cold-start resolver. Before the
// fix, serveDigest fell through to tryPeerFallback whose empty-DHT
// branch calls s.coldStart.Resolve - which can issue please_pull RPCs
// and trigger an HRW-designated puller to origin-pull the digest. A
// HEAD is supposed to be a no-side-effects metadata probe.
//
// Required behavior:
// - cold-start invocations = 0
// - peer fetches = 0
// - origin.Pull starts = 0 (p2p_origin_pull_total)
// - origin GETs upstream = 0
// - origin HEADs upstream = 1 (the only available metadata source)
func TestMirror_HEAD_CacheMiss_DHTEmpty_DoesNotConsultColdStart(t *testing.T) {
	body := []byte("metadata-probe-target")
	d := digestOf(body)

	stack := newHeadTestStack(t,
		map[digest.Digest][]byte{d: body},
		nil, // empty DHT - this is the case where cold-start used to fire
	)

	req, _ := http.NewRequest(http.MethodHead, stack.srv.URL+"/v2/r/blobs/"+d.String(), nil)

	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}

	_, _ = io.Copy(io.Discard, resp.Body) //nolint:errcheck // best-effort
	resp.Body.Close()

	if resp.StatusCode != 200 {
		t.Fatalf("HEAD status = %d, want 200", resp.StatusCode)
	}

	if n := atomic.LoadInt32(stack.coldStartCalls); n != 0 {
		t.Errorf("cold-start invocations = %d, want 0 (HEAD must be metadata-only - please_pull on a probe is a the stampede risk)", n)
	}

	if n := atomic.LoadInt32(stack.peerFetches); n != 0 {
		t.Errorf("peer fetches = %d, want 0 (HEAD must not cache-warm)", n)
	}

	if n := atomic.LoadInt32(stack.pullStarts); n != 0 {
		t.Errorf("origin.Pull starts = %d, want 0 (HEAD must take origin.Head, never bump p2p_origin_pull_total)", n)
	}

	if n := atomic.LoadInt32(stack.originPullHits); n != 0 {
		t.Errorf("upstream GET hits = %d, want 0 (HEAD must never issue a GET to origin)", n)
	}

	if n := atomic.LoadInt32(stack.originHeadHits); n != 1 {
		t.Errorf("upstream HEAD hits = %d, want 1 (HEAD must issue exactly one metadata round-trip)", n)
	}
}

// TestMirror_HEAD_CacheMiss_DHTProviders_UsesPeerMetadata pins the
// peer-first metadata path. A HEAD may query a peer's uncapped transfer HEAD,
// but it must not GET the body, warm the local cache, consult cold-start, or
// contact origin when the peer has the digest.
//
// The provider points at a real h2c transfer server holding the body. A
// misrouted peer GET would trip peerFetches; the metadata HEAD does not.
func TestMirror_HEAD_CacheMiss_DHTProviders_UsesPeerMetadata(t *testing.T) {
	body := []byte("provider-has-it-but-head-does-not-care")
	d := digestOf(body)

	peerCache := fakes.NewCache()
	peerCache.Put(d, body)
	peerAddr := startPeerTransfer(t, peerCache)

	stack := newHeadTestStack(t,
		map[digest.Digest][]byte{d: body},
		map[digest.Digest][]ifaces.Provider{d: {{NodeID: "peer-a", Addr: peerAddr}}},
	)

	req, _ := http.NewRequest(http.MethodHead, stack.srv.URL+"/v2/r/blobs/"+d.String(), nil)

	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}

	_, _ = io.Copy(io.Discard, resp.Body) //nolint:errcheck // best-effort
	resp.Body.Close()

	if resp.StatusCode != 200 {
		t.Fatalf("HEAD status = %d, want 200", resp.StatusCode)
	}

	if n := atomic.LoadInt32(stack.peerFetches); n != 0 {
		t.Errorf("peer fetches = %d, want 0 (HEAD must not body-GET from a peer even when the DHT has providers)", n)
	}

	if n := atomic.LoadInt32(stack.coldStartCalls); n != 0 {
		t.Errorf("cold-start invocations = %d, want 0 (HEAD must not consult cold-start)", n)
	}

	if n := atomic.LoadInt32(stack.pullStarts); n != 0 {
		t.Errorf("origin.Pull starts = %d, want 0", n)
	}

	if n := atomic.LoadInt32(stack.originHeadHits); n != 0 {
		t.Errorf("upstream HEAD hits = %d, want 0 (peer metadata must avoid origin)", n)
	}
}

func TestMirror_HEAD_CacheMiss_StaleProviderFallsBackToOrigin(t *testing.T) {
	body := []byte("origin-metadata-after-stale-peer")
	d := digestOf(body)

	peerAddr := startPeerTransfer(t, fakes.NewCache())
	stack := newHeadTestStack(t,
		map[digest.Digest][]byte{d: body},
		map[digest.Digest][]ifaces.Provider{d: {{NodeID: "stale-peer", Addr: peerAddr}}},
	)

	req, _ := http.NewRequest(http.MethodHead, stack.srv.URL+"/v2/r/blobs/"+d.String(), nil)

	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}

	resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		t.Fatalf("HEAD status = %d, want 200", resp.StatusCode)
	}

	if n := atomic.LoadInt32(stack.originHeadHits); n != 1 {
		t.Errorf("upstream HEAD hits = %d, want 1 after stale peer", n)
	}

	if n := atomic.LoadInt32(stack.peerFetches); n != 0 {
		t.Errorf("peer body fetches = %d, want 0", n)
	}
}

func TestMirror_HEAD_CanceledRequestDoesNotQuarantinePeer(t *testing.T) {
	body := []byte("peer-metadata-after-canceled-request")
	d := digestOf(body)
	provider := ifaces.Provider{NodeID: "peer-a", Addr: "peer-a:5001"}
	dht := fakes.NewDHT()
	dht.Inject(d, provider)

	dialer := &cancelThenMetadataDialer{
		firstStarted: make(chan struct{}),
		size:         int64(len(body)),
	}
	stack := newHeadTestStack(t,
		map[digest.Digest][]byte{d: body},
		nil,
		mirror.WithDiscovery(dht, dialer),
	)

	firstCtx, cancel := context.WithCancel(context.Background())
	firstReq, _ := http.NewRequestWithContext(firstCtx, http.MethodHead, stack.srv.URL+"/v2/r/blobs/"+d.String(), nil)
	firstDone := make(chan struct{})

	go func() {
		resp, err := http.DefaultClient.Do(firstReq)
		if err == nil {
			resp.Body.Close()
		}

		close(firstDone)
	}()

	<-dialer.firstStarted
	cancel()
	<-firstDone

	secondReq, _ := http.NewRequest(http.MethodHead, stack.srv.URL+"/v2/r/blobs/"+d.String(), nil)

	secondResp, err := http.DefaultClient.Do(secondReq)
	if err != nil {
		t.Fatal(err)
	}

	secondResp.Body.Close()

	if secondResp.StatusCode != http.StatusOK {
		t.Fatalf("second HEAD status = %d, want 200", secondResp.StatusCode)
	}

	if got := dialer.calls.Load(); got != 2 {
		t.Errorf("peer metadata calls = %d, want 2", got)
	}
}

func TestMirror_GET_LiveStreamEarlyHeadersUsePeerMetadata(t *testing.T) {
	body := []byte("peer-body-with-peer-metadata")
	d := digestOf(body)

	peerCache := fakes.NewCache()
	peerCache.Put(d, body)
	peerAddr := startPeerTransfer(t, peerCache)
	stack := newHeadTestStack(t,
		map[digest.Digest][]byte{d: body},
		map[digest.Digest][]ifaces.Provider{d: {{NodeID: "peer-a", Addr: peerAddr}}},
		mirror.WithLiveStreamThrough(),
		mirror.WithPeerRediscover(time.Second, 10*time.Millisecond),
	)

	resp, err := http.Get(stack.srv.URL + "/v2/r/blobs/" + d.String())
	if err != nil {
		t.Fatal(err)
	}

	got, _ := io.ReadAll(resp.Body)
	resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET status = %d, want 200", resp.StatusCode)
	}

	if string(got) != string(body) {
		t.Fatalf("GET body = %q, want %q", got, body)
	}

	if n := atomic.LoadInt32(stack.originHeadHits); n != 0 {
		t.Errorf("upstream HEAD hits = %d, want 0 (peer metadata must supply early headers)", n)
	}

	if n := atomic.LoadInt32(stack.originPullHits); n != 0 {
		t.Errorf("upstream GET hits = %d, want 0", n)
	}

	if n := atomic.LoadInt32(stack.peerFetches); n != 1 {
		t.Errorf("peer body fetches = %d, want 1", n)
	}
}
