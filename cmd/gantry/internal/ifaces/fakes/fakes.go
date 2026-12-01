// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package fakes provides in-memory implementations of the ifaces interfaces
// for unit and integration tests. They are intentionally simple and exposed
// at package scope so test code in any package can wire up a complete agent
// without touching libp2p, Kubernetes, or the filesystem.
package fakes

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"sync"
	"time"

	"github.com/containerd/errdefs"

	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
)

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

// Cache is an in-memory ifaces.LocalContentStore. Safe for concurrent use.
type Cache struct {
	mu      sync.Mutex
	entries map[string][]byte
}

func NewCache() *Cache { return &Cache{entries: map[string][]byte{}} }

func (c *Cache) Has(_ context.Context, d digest.Digest) (bool, error) {
	c.mu.Lock()
	defer c.mu.Unlock()

	_, ok := c.entries[d.String()]

	return ok, nil
}

func (c *Cache) Open(_ context.Context, d digest.Digest) (io.ReadCloser, int64, error) {
	c.mu.Lock()
	defer c.mu.Unlock()

	b, ok := c.entries[d.String()]
	if !ok {
		return nil, 0, &ifaces.ErrNotFound{Digest: d}
	}

	return io.NopCloser(bytes.NewReader(b)), int64(len(b)), nil
}

func (c *Cache) Writer(_ context.Context, d digest.Digest) (ifaces.ContentWriter, error) {
	return &contentWriter{cache: c, want: d, h: sha256.New()}, nil
}

// Put injects a pre-verified entry directly. Intended for test setup.
func (c *Cache) Put(d digest.Digest, body []byte) {
	c.mu.Lock()
	defer c.mu.Unlock()

	c.entries[d.String()] = body
}

type contentWriter struct {
	cache *Cache
	want  digest.Digest
	h     interface {
		io.Writer
		Sum([]byte) []byte
	}
	buf  bytes.Buffer
	done bool
}

func (w *contentWriter) Write(p []byte) (int, error) {
	if w.done {
		return 0, errors.New("write after commit/abort")
	}

	_, _ = w.h.Write(p) //nolint:errcheck // best-effort write

	return w.buf.Write(p)
}

func (w *contentWriter) Commit(_ context.Context) error {
	if w.done {
		return errors.New("commit after commit/abort")
	}

	w.done = true

	got := hex.EncodeToString(w.h.Sum(nil))
	if got != w.want.Hex() {
		// Wrap errdefs.ErrFailedPrecondition so callers classify this the
		// same way they classify a real containerd content-store Commit
		// digest/size mismatch (which wraps the same sentinel), rather
		// than relying on the human-readable message text.
		return fmt.Errorf("digest mismatch: got sha256:%s, want %s: %w", got, w.want.String(), errdefs.ErrFailedPrecondition)
	}

	w.cache.mu.Lock()
	defer w.cache.mu.Unlock()

	w.cache.entries[w.want.String()] = append([]byte(nil), w.buf.Bytes()...)

	return nil
}

func (w *contentWriter) Abort(_ context.Context) error {
	w.done = true
	w.buf.Reset()

	return nil
}

// ---------------------------------------------------------------------------
// OriginPuller
// ---------------------------------------------------------------------------

// OriginPuller is an in-memory ifaces.OriginPuller. Entries seeded via Put
// are served verbatim; unset references return *ifaces.OriginError with
// FailureNotFound.
type OriginPuller struct {
	mu      sync.Mutex
	entries map[string][]byte
	// PullCount records pull attempts per digest for assertions.
	pullCount map[string]int
	// HeadCount records HEAD attempts per digest for assertions
	// (used by mirror tests to assert that HEAD on a cache miss
	// routes through Head, NOT through Pull - see
	// TestMirror_OriginSuccessMetric_FiresOnlyOnCacheCommit's HEAD
	// subtest).
	headCount map[string]int
}

func NewOriginPuller() *OriginPuller {
	return &OriginPuller{
		entries:   map[string][]byte{},
		pullCount: map[string]int{},
		headCount: map[string]int{},
	}
}

func (o *OriginPuller) Put(d digest.Digest, body []byte) {
	o.mu.Lock()
	defer o.mu.Unlock()

	o.entries[d.String()] = body
}

func (o *OriginPuller) Pull(_ context.Context, ref ifaces.OriginRef) (io.ReadCloser, int64, error) {
	o.mu.Lock()
	defer o.mu.Unlock()

	o.pullCount[ref.Digest.String()]++

	b, ok := o.entries[ref.Digest.String()]
	if !ok {
		return nil, 0, &ifaces.OriginError{Ref: ref, Class: ifaces.FailureNotFound, Err: errors.New("404")}
	}

	return io.NopCloser(bytes.NewReader(b)), int64(len(b)), nil
}

// Head implements ifaces.OriginPuller. The fake returns the same size
// it would have served from Pull (so callers that HEAD-then-GET see a
// consistent Content-Length) without consuming a Pull slot. The fake
// returns an empty content-type - tests that care about the
// HEAD-time media type should use a custom origin double.
func (o *OriginPuller) Head(_ context.Context, ref ifaces.OriginRef) (int64, string, error) {
	o.mu.Lock()
	defer o.mu.Unlock()

	o.headCount[ref.Digest.String()]++

	b, ok := o.entries[ref.Digest.String()]
	if !ok {
		return 0, "", &ifaces.OriginError{Ref: ref, Class: ifaces.FailureNotFound, Err: errors.New("404")}
	}

	return int64(len(b)), "", nil
}

// PullCount returns the number of Pull invocations seen for d.
func (o *OriginPuller) PullCount(d digest.Digest) int {
	o.mu.Lock()
	defer o.mu.Unlock()

	return o.pullCount[d.String()]
}

// HeadCount returns the number of Head invocations seen for d.
func (o *OriginPuller) HeadCount(d digest.Digest) int {
	o.mu.Lock()
	defer o.mu.Unlock()

	return o.headCount[d.String()]
}

// ---------------------------------------------------------------------------
// PeerDialer
// ---------------------------------------------------------------------------

// PeerDialer routes FetchFromPeer to a per-address ifaces.LocalContentStore. Tests wire
// each "peer's" local cache into this map.
type PeerDialer struct {
	mu     sync.Mutex
	peers  map[string]ifaces.LocalContentStore
	failOn map[string]error // address -> error (transport-level failure)
}

func NewPeerDialer() *PeerDialer {
	return &PeerDialer{peers: map[string]ifaces.LocalContentStore{}, failOn: map[string]error{}}
}

func (p *PeerDialer) Register(addr string, cache ifaces.LocalContentStore) {
	p.mu.Lock()
	defer p.mu.Unlock()

	p.peers[addr] = cache
}

// FailOn forces FetchFromPeer to return err for any request to addr. Used to
// model unreachable peers in tests.
func (p *PeerDialer) FailOn(addr string, err error) {
	p.mu.Lock()
	defer p.mu.Unlock()

	p.failOn[addr] = err
}

func (p *PeerDialer) HeadFromPeer(ctx context.Context, addr string, ref ifaces.OriginRef) (int64, string, error) {
	p.mu.Lock()
	cache, ok := p.peers[addr]
	failErr, failing := p.failOn[addr]
	p.mu.Unlock()

	if failing {
		return 0, "", failErr
	}

	if !ok {
		return 0, "", fmt.Errorf("fakes: no peer registered at %q", addr)
	}

	rc, size, err := cache.Open(ctx, ref.Digest)
	if err != nil {
		return 0, "", err
	}

	_ = rc.Close() //nolint:errcheck // best-effort close

	contentType := "application/octet-stream"
	if ref.Kind == ifaces.KindManifest {
		contentType = "application/vnd.oci.image.manifest.v1+json"
	}

	return size, contentType, nil
}

func (p *PeerDialer) FetchFromPeer(ctx context.Context, addr string, ref ifaces.OriginRef) (io.ReadCloser, int64, string, error) {
	p.mu.Lock()
	cache, ok := p.peers[addr]
	failErr, failing := p.failOn[addr]
	p.mu.Unlock()

	if failing {
		return nil, 0, "", failErr
	}

	if !ok {
		return nil, 0, "", fmt.Errorf("fakes: no peer registered at %q", addr)
	}

	rc, size, err := cache.Open(ctx, ref.Digest)
	if err != nil {
		return nil, 0, "", err
	}

	contentType := "application/octet-stream"
	if ref.Kind == ifaces.KindManifest {
		contentType = "application/vnd.oci.image.manifest.v1+json"
	}

	if ref.Offset <= 0 {
		return rc, size, contentType, nil
	}

	if ref.Offset >= size {
		_ = rc.Close() //nolint:errcheck // best-effort close
		return nil, 0, "", fmt.Errorf("fakes: peer offset %d outside content size %d", ref.Offset, size)
	}

	if _, err := io.CopyN(io.Discard, rc, ref.Offset); err != nil {
		_ = rc.Close() //nolint:errcheck // best-effort close
		return nil, 0, "", err
	}

	return rc, size, contentType, nil
}

// ---------------------------------------------------------------------------
// DHT
// ---------------------------------------------------------------------------

// DHT is an in-memory ifaces.DHT. Provides and FindProviders share a
// digest->providers map, and Health returns a configurable score.
type DHT struct {
	mu           sync.Mutex
	providers    map[string][]ifaces.Provider
	health       float64
	provideCall  map[string]int
	withdrawCall map[string]int
	findErr      error
	findCalls    int
	streamCalls  int
}

func NewDHT() *DHT {
	return &DHT{
		providers:    map[string][]ifaces.Provider{},
		health:       1.0,
		provideCall:  map[string]int{},
		withdrawCall: map[string]int{},
	}
}

func (d *DHT) SetHealth(score float64) {
	d.mu.Lock()
	defer d.mu.Unlock()

	d.health = score
}

// SetFindProvidersError programs the next (and all subsequent)
// FindProviders calls to return err. Pass nil to clear. Useful for
// regression tests that exercise the DHT-error fallback path.
func (d *DHT) SetFindProvidersError(err error) {
	d.mu.Lock()
	defer d.mu.Unlock()

	d.findErr = err
}

func (d *DHT) Health() float64 {
	d.mu.Lock()
	defer d.mu.Unlock()

	return d.health
}

func (d *DHT) Provide(_ context.Context, dg digest.Digest) error {
	d.mu.Lock()
	defer d.mu.Unlock()

	d.provideCall[dg.String()]++

	return nil
}

// ProvideCount returns the number of times Provide was called for dg.
// Used by tests that assert the-step-7 re-advertise path fires.
func (d *DHT) ProvideCount(dg digest.Digest) int {
	d.mu.Lock()
	defer d.mu.Unlock()

	return d.provideCall[dg.String()]
}

// Withdraw implements ifaces.DHT. Tracks per-digest call counts so
// tests of the advertiser's eviction path can assert the hint fires
// exactly once per withdrawn digest.
func (d *DHT) Withdraw(_ context.Context, dg digest.Digest) error {
	d.mu.Lock()
	defer d.mu.Unlock()

	d.withdrawCall[dg.String()]++

	return nil
}

// WithdrawCount returns the number of times Withdraw was called for dg.
func (d *DHT) WithdrawCount(dg digest.Digest) int {
	d.mu.Lock()
	defer d.mu.Unlock()

	return d.withdrawCall[dg.String()]
}

// Inject seeds the provider list for a digest.
func (d *DHT) Inject(dg digest.Digest, providers ...ifaces.Provider) {
	d.mu.Lock()
	defer d.mu.Unlock()

	d.providers[dg.String()] = append([]ifaces.Provider(nil), providers...)
}

func (d *DHT) FindProviders(_ context.Context, dg digest.Digest) ([]ifaces.Provider, error) {
	d.mu.Lock()
	defer d.mu.Unlock()

	d.findCalls++

	if d.findErr != nil {
		return nil, d.findErr
	}

	src := d.providers[dg.String()]
	out := make([]ifaces.Provider, len(src))
	copy(out, src)

	return out, nil
}

// StreamProviders implements ifaces.ProviderStreamer over the same injected
// providers as FindProviders, without a result cap.
func (d *DHT) StreamProviders(ctx context.Context, dg digest.Digest, _ time.Duration) (<-chan ifaces.Provider, func() error) {
	d.mu.Lock()
	d.streamCalls++
	findErr := d.findErr
	providers := append([]ifaces.Provider(nil), d.providers[dg.String()]...)
	d.mu.Unlock()

	out := make(chan ifaces.Provider)

	go func() {
		defer close(out)

		if findErr != nil {
			return
		}

		for _, provider := range providers {
			select {
			case out <- provider:
			case <-ctx.Done():
				return
			}
		}
	}()

	return out, func() error { return findErr }
}

// LookupCalls returns how many FindProviders and StreamProviders calls the
// fake has served.
func (d *DHT) LookupCalls() (find, stream int) {
	d.mu.Lock()
	defer d.mu.Unlock()

	return d.findCalls, d.streamCalls
}

// ---------------------------------------------------------------------------
// Coordinator
// ---------------------------------------------------------------------------

// Coordinator is an in-memory ifaces.Coordinator. Per-peer responses are
// programmed via Program.
type Coordinator struct {
	mu sync.Mutex

	intent     map[key]ifaces.PullIntent
	pleasePull map[key][]ifaces.PleasePullOutcome
}

type key struct {
	peer   ifaces.NodeID
	digest string
}

func NewCoordinator() *Coordinator {
	return &Coordinator{
		intent:     map[key]ifaces.PullIntent{},
		pleasePull: map[key][]ifaces.PleasePullOutcome{},
	}
}

// ProgramIntent sets the canned PullIntent response for (peer, d).
func (c *Coordinator) ProgramIntent(peer ifaces.NodeID, d digest.Digest, intent ifaces.PullIntent) {
	c.mu.Lock()
	defer c.mu.Unlock()

	c.intent[key{peer, d.String()}] = intent
}

// ProgramPleasePull sets the canned per-digest outcome for (peer, d). Tests
// programming a batched please_pull MUST seed each digest.
func (c *Coordinator) ProgramPleasePull(peer ifaces.NodeID, d digest.Digest, outcome ifaces.PleasePullOutcome) {
	c.mu.Lock()
	defer c.mu.Unlock()

	c.pleasePull[key{peer, d.String()}] = append(c.pleasePull[key{peer, d.String()}], outcome)
}

func (c *Coordinator) PullIntentQuery(_ context.Context, peer ifaces.NodeID, d digest.Digest) (ifaces.PullIntent, error) {
	c.mu.Lock()
	defer c.mu.Unlock()

	intent, ok := c.intent[key{peer, d.String()}]
	if !ok {
		return ifaces.PullIntent{}, fmt.Errorf("fakes: no intent programmed for (%s, %s)", peer, d)
	}

	return intent, nil
}

func (c *Coordinator) PleasePull(_ context.Context, peer ifaces.NodeID, _, _ string, _ ifaces.OriginRefKind, digests []digest.Digest) ([]ifaces.PleasePullOutcome, error) {
	c.mu.Lock()
	defer c.mu.Unlock()

	out := make([]ifaces.PleasePullOutcome, 0, len(digests))
	for _, d := range digests {
		queue := c.pleasePull[key{peer, d.String()}]
		if len(queue) == 0 {
			return nil, fmt.Errorf("fakes: no please_pull outcome programmed for (%s, %s)", peer, d)
		}

		out = append(out, queue[0])
		c.pleasePull[key{peer, d.String()}] = queue[1:]
	}

	return out, nil
}

// Compile-time assertions that the fakes implement the interfaces.
var (
	_ ifaces.LocalContentStore = (*Cache)(nil)
	_ ifaces.OriginPuller      = (*OriginPuller)(nil)
	_ ifaces.PeerDialer        = (*PeerDialer)(nil)
	_ ifaces.DHT               = (*DHT)(nil)
	_ ifaces.Coordinator       = (*Coordinator)(nil)
)

// helper to keep go vet happy on unused time import in case of future trims
var _ = time.Now
