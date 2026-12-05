// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/coord"
	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces/fakes"
	"github.com/Azure/unbounded/cmd/gantry/internal/inflight"
	"github.com/Azure/unbounded/cmd/gantry/internal/negcache"
	"github.com/Azure/unbounded/cmd/gantry/internal/registryauth"
)

type commitOnlyCache struct{}

func (commitOnlyCache) Has(context.Context, digest.Digest) (bool, error) { return false, nil }
func (commitOnlyCache) Open(context.Context, digest.Digest) (io.ReadCloser, int64, error) {
	return nil, 0, &ifaces.ErrNotFound{}
}

func (commitOnlyCache) Writer(context.Context, digest.Digest) (ifaces.ContentWriter, error) {
	return commitOnlyWriter{}, nil
}

type commitOnlyWriter struct{}

func (commitOnlyWriter) Write(p []byte) (int, error)  { return len(p), nil }
func (commitOnlyWriter) Commit(context.Context) error { return nil }
func (commitOnlyWriter) Abort(context.Context) error  { return nil }

type contextAwareCache struct{}

func (contextAwareCache) Has(ctx context.Context, _ digest.Digest) (bool, error) {
	if err := ctx.Err(); err != nil {
		return false, err
	}

	return false, nil
}

func (contextAwareCache) Open(context.Context, digest.Digest) (io.ReadCloser, int64, error) {
	return nil, 0, &ifaces.ErrNotFound{}
}

func (contextAwareCache) Writer(context.Context, digest.Digest) (ifaces.ContentWriter, error) {
	return nil, errors.New("unexpected writer call")
}

type contextBoundCache struct {
	committed []byte
}

func (c *contextBoundCache) Has(context.Context, digest.Digest) (bool, error) {
	return len(c.committed) > 0, nil
}

func (c *contextBoundCache) Open(_ context.Context, d digest.Digest) (io.ReadCloser, int64, error) {
	if len(c.committed) == 0 {
		return nil, 0, &ifaces.ErrNotFound{Digest: d}
	}

	return io.NopCloser(strings.NewReader(string(c.committed))), int64(len(c.committed)), nil
}

func (c *contextBoundCache) Writer(ctx context.Context, _ digest.Digest) (ifaces.ContentWriter, error) {
	return &contextBoundWriter{ctx: ctx, cache: c}, nil
}

type contextBoundWriter struct {
	ctx       context.Context
	cache     *contextBoundCache
	body      []byte
	committed bool
}

func (w *contextBoundWriter) Write(p []byte) (int, error) {
	if err := w.ctx.Err(); err != nil {
		return 0, err
	}

	w.body = append(w.body, p...)

	return len(p), nil
}

func (w *contextBoundWriter) Commit(context.Context) error {
	if err := w.ctx.Err(); err != nil {
		return err
	}

	w.cache.committed = append([]byte(nil), w.body...)
	w.committed = true

	return nil
}

func (w *contextBoundWriter) Abort(context.Context) error {
	if !w.committed {
		w.body = nil
	}

	return nil
}

type blockingOriginPuller struct {
	started chan struct{}
	release chan struct{}
	starts  atomic.Int64
}

func newBlockingOriginPuller() *blockingOriginPuller {
	return &blockingOriginPuller{
		started: make(chan struct{}, 1),
		release: make(chan struct{}),
	}
}

func (p *blockingOriginPuller) Pull(ctx context.Context, ref ifaces.OriginRef) (io.ReadCloser, int64, error) {
	p.starts.Add(1)

	select {
	case p.started <- struct{}{}:
	default:
	}

	select {
	case <-p.release:
		body := ref.Digest.String()

		return io.NopCloser(strings.NewReader(body)), int64(len(body)), nil
	case <-ctx.Done():
		return nil, 0, ctx.Err()
	}
}

func (p *blockingOriginPuller) Head(context.Context, ifaces.OriginRef) (int64, string, error) {
	return 0, "", nil
}

type authorizationRecordingOriginPuller struct {
	body []byte
	seen chan string
}

func (p *authorizationRecordingOriginPuller) Pull(ctx context.Context, _ ifaces.OriginRef) (io.ReadCloser, int64, error) {
	p.seen <- registryauth.Authorization(ctx)

	return io.NopCloser(strings.NewReader(string(p.body))), int64(len(p.body)), nil
}

func (p *authorizationRecordingOriginPuller) Head(context.Context, ifaces.OriginRef) (int64, string, error) {
	return int64(len(p.body)), "", nil
}

type contextBlockingReader struct {
	ctx context.Context
}

func (r contextBlockingReader) Read([]byte) (int, error) {
	<-r.ctx.Done()

	return 0, r.ctx.Err()
}

type pacedReader struct {
	remaining int
	delay     time.Duration
}

type originTimeoutError struct{}

func (originTimeoutError) Error() string   { return "timed out" }
func (originTimeoutError) Timeout() bool   { return true }
func (originTimeoutError) Temporary() bool { return true }

type offsetRecordingOrigin struct {
	body        []byte
	offsets     []int64
	rejectRange bool
	fail        bool
}

func (o *offsetRecordingOrigin) Pull(_ context.Context, ref ifaces.OriginRef) (io.ReadCloser, int64, error) {
	o.offsets = append(o.offsets, ref.Offset)

	if o.fail {
		return nil, 0, errors.New("transient origin failure")
	}

	if ref.Offset > 0 && o.rejectRange {
		return nil, 0, &ifaces.OriginError{
			Ref:   ref,
			Class: ifaces.FailureTransient,
			Err:   &ifaces.ErrRangeUnsupported{Offset: ref.Offset, Reason: "status 200 OK"},
		}
	}

	return io.NopCloser(bytes.NewReader(o.body[ref.Offset:])), int64(len(o.body)), nil
}

func (o *offsetRecordingOrigin) Head(context.Context, ifaces.OriginRef) (int64, string, error) {
	return int64(len(o.body)), "application/octet-stream", nil
}

type resumableTestCache struct {
	expected  digest.Digest
	partial   []byte
	committed []byte
	aborts    int
}

func (c *resumableTestCache) Has(context.Context, digest.Digest) (bool, error) {
	return c.committed != nil, nil
}

func (c *resumableTestCache) Open(_ context.Context, d digest.Digest) (io.ReadCloser, int64, error) {
	if c.committed == nil {
		return nil, 0, &ifaces.ErrNotFound{Digest: d}
	}

	return io.NopCloser(bytes.NewReader(c.committed)), int64(len(c.committed)), nil
}

func (c *resumableTestCache) Writer(context.Context, digest.Digest) (ifaces.ContentWriter, error) {
	return &resumableTestWriter{cache: c}, nil
}

func (c *resumableTestCache) ResumeWriter(context.Context, digest.Digest) (ifaces.ContentWriter, int64, error) {
	w := &resumableTestWriter{cache: c}
	_, _ = w.body.Write(c.partial)

	return w, int64(len(c.partial)), nil
}

type resumableTestWriter struct {
	cache     *resumableTestCache
	body      bytes.Buffer
	finalized bool
}

func (w *resumableTestWriter) Write(p []byte) (int, error) { return w.body.Write(p) }

func (w *resumableTestWriter) Commit(context.Context) error {
	if got := trackerDigestOf(w.body.Bytes()); got != w.cache.expected {
		return fmt.Errorf("digest = %s; want %s", got, w.cache.expected)
	}

	w.cache.committed = append([]byte(nil), w.body.Bytes()...)
	w.cache.partial = nil
	w.finalized = true

	return nil
}

func (w *resumableTestWriter) Abort(context.Context) error {
	if !w.finalized {
		w.cache.partial = nil
		w.cache.aborts++
		w.finalized = true
	}

	return nil
}

func (w *resumableTestWriter) Preserve() error {
	if !w.finalized {
		w.cache.partial = append([]byte(nil), w.body.Bytes()...)
		w.finalized = true
	}

	return nil
}

func (r *pacedReader) Read(p []byte) (int, error) {
	if r.remaining == 0 {
		return 0, io.EOF
	}

	timer := time.NewTimer(r.delay)
	defer timer.Stop()

	<-timer.C

	p[0] = 'x'
	r.remaining--

	return 1, nil
}

func TestCopyWithOriginProgressTimeoutCancelsIdleBody(t *testing.T) {
	ctx, cancel := context.WithCancelCause(context.Background())
	defer cancel(nil)

	_, err := copyWithOriginProgressTimeout(ctx, cancel, io.Discard, contextBlockingReader{ctx: ctx}, 20*time.Millisecond)
	if !errors.Is(err, errOriginPullNoProgress) {
		t.Fatalf("copy error = %v; want %v", err, errOriginPullNoProgress)
	}
}

func TestCopyWithOriginProgressTimeoutAllowsLongProgressingBody(t *testing.T) {
	ctx, cancel := context.WithCancelCause(context.Background())
	defer cancel(nil)

	const chunks = 5

	started := time.Now()

	written, err := copyWithOriginProgressTimeout(ctx, cancel, io.Discard, &pacedReader{remaining: chunks, delay: 15 * time.Millisecond}, 40*time.Millisecond)
	if err != nil {
		t.Fatalf("copy: %v", err)
	}

	if written != chunks {
		t.Fatalf("written = %d; want %d", written, chunks)
	}

	if elapsed := time.Since(started); elapsed <= 40*time.Millisecond {
		t.Fatalf("copy elapsed = %v; want longer than one progress timeout", elapsed)
	}
}

func TestRunOriginPullKeepsWriterContextAlive(t *testing.T) {
	body := []byte("writer-context-must-outlive-open")
	d := trackerDigestOf(body)
	originPuller := fakes.NewOriginPuller()
	originPuller.Put(d, body)

	cache := &contextBoundCache{}
	h, _, _ := inflight.New(inflight.DefaultStalls(), nil).Start(d, ifaces.KindBlob, 0)
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	var successes int

	runOriginPull(context.Background(), originPuller, cache, nil, logger, h, "registry.example.com", "library/test", d, ifaces.KindBlob, time.Minute,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) { successes++ },
		func(string, string) {},
		leaseMetricHooks{},
	)

	if string(cache.committed) != string(body) {
		t.Fatalf("committed = %q; want %q", cache.committed, body)
	}

	if successes != 1 {
		t.Fatalf("successes = %d; want 1", successes)
	}
}

func TestOriginPullDeadlineOwner(t *testing.T) {
	progressCtx, progressCancel := context.WithCancelCause(context.Background())
	progressCancel(errOriginPullNoProgress)

	callerCtx, callerCancel := context.WithCancel(context.Background())
	callerCancel()

	tests := []struct {
		name string
		ctx  context.Context
		err  error
		want string
	}{
		{name: "progress", ctx: progressCtx, err: context.Canceled, want: "progress"},
		{name: "caller", ctx: callerCtx, err: context.Canceled, want: "caller"},
		{name: "transport", ctx: context.Background(), err: originTimeoutError{}, want: "transport"},
		{name: "none", ctx: context.Background(), err: errors.New("failed"), want: "none"},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			if got := originPullDeadlineOwner(test.ctx, test.err); got != test.want {
				t.Fatalf("owner = %q; want %q", got, test.want)
			}
		})
	}
}

func TestRunOriginPullResumesPartialIngest(t *testing.T) {
	body := []byte("partial-then-completed")
	d := trackerDigestOf(body)
	originPuller := &offsetRecordingOrigin{body: body}
	cache := &resumableTestCache{expected: d, partial: append([]byte(nil), body[:8]...)}
	h, _, _ := inflight.New(inflight.DefaultStalls(), nil).Start(d, ifaces.KindBlob, 0)
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	var successes int

	runOriginPull(context.Background(), originPuller, cache, nil, logger, h, "registry.example.com", "library/test", d, ifaces.KindBlob, 0,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) { successes++ },
		func(string, string) {},
		leaseMetricHooks{},
	)

	if !slices.Equal(originPuller.offsets, []int64{8}) {
		t.Fatalf("origin offsets = %v; want [8]", originPuller.offsets)
	}

	if !bytes.Equal(cache.committed, body) {
		t.Fatalf("committed body = %q; want %q", cache.committed, body)
	}

	if successes != 1 {
		t.Fatalf("successes = %d; want 1", successes)
	}
}

func TestRunOriginPullRestartsWhenRangeUnsupported(t *testing.T) {
	body := []byte("partial-restarted-from-zero")
	d := trackerDigestOf(body)
	originPuller := &offsetRecordingOrigin{body: body, rejectRange: true}
	cache := &resumableTestCache{expected: d, partial: append([]byte(nil), body[:8]...)}
	h, _, _ := inflight.New(inflight.DefaultStalls(), nil).Start(d, ifaces.KindBlob, 0)
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	runOriginPull(context.Background(), originPuller, cache, nil, logger, h, "registry.example.com", "library/test", d, ifaces.KindBlob, 0,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) {},
		func(string, string) {},
		leaseMetricHooks{},
	)

	if !slices.Equal(originPuller.offsets, []int64{8, 0}) {
		t.Fatalf("origin offsets = %v; want [8 0]", originPuller.offsets)
	}

	if cache.aborts != 1 {
		t.Fatalf("aborts = %d; want 1", cache.aborts)
	}

	if !bytes.Equal(cache.committed, body) {
		t.Fatalf("committed body = %q; want %q", cache.committed, body)
	}
}

func TestRunOriginPullPreservesPartialOnTransientFailure(t *testing.T) {
	body := []byte("partial-preserved")
	d := trackerDigestOf(body)
	originPuller := &offsetRecordingOrigin{body: body, fail: true}
	cache := &resumableTestCache{expected: d, partial: append([]byte(nil), body[:8]...)}
	h, _, _ := inflight.New(inflight.DefaultStalls(), nil).Start(d, ifaces.KindBlob, 0)
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	runOriginPull(context.Background(), originPuller, cache, nil, logger, h, "registry.example.com", "library/test", d, ifaces.KindBlob, 0,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) {},
		func(string, string) {},
		leaseMetricHooks{},
	)

	if !bytes.Equal(cache.partial, body[:8]) {
		t.Fatalf("partial body = %q; want %q", cache.partial, body[:8])
	}

	if cache.aborts != 0 {
		t.Fatalf("aborts = %d; want 0", cache.aborts)
	}
}

func TestRunOriginPull_ReopenFailurePreventsAdvertiseAndSuccess(t *testing.T) {
	body := []byte("committed-but-not-reopenable")
	d := trackerDigestOf(body)
	originPuller := fakes.NewOriginPuller()
	originPuller.Put(d, body)
	h, _, _ := inflight.New(inflight.DefaultStalls(), nil).Start(d, ifaces.KindBlob, 0)
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	var markPresent, successes, downstream int32

	runOriginPull(context.Background(), originPuller, commitOnlyCache{}, nil, logger, h, "registry.example.com", "library/test", d, ifaces.KindBlob, time.Minute,
		func(context.Context, digest.Digest) bool {
			atomic.AddInt32(&markPresent, 1)
			return true
		},
		func(string, int64) { atomic.AddInt32(&successes, 1) },
		func(string, string) { atomic.AddInt32(&downstream, 1) },
		leaseMetricHooks{},
	)

	if got := atomic.LoadInt32(&markPresent); got != 0 {
		t.Fatalf("markPresent calls = %d, want 0 when reopen fails", got)
	}

	if got := atomic.LoadInt32(&successes); got != 0 {
		t.Fatalf("success calls = %d, want 0 when reopen fails", got)
	}

	if got := atomic.LoadInt32(&downstream); got != 1 {
		t.Fatalf("downstream failures = %d, want 1", got)
	}
}

func TestRunOriginPull_MarkPresentFailurePreventsSuccess(t *testing.T) {
	body := []byte("commit-reopen-ok-advertise-fails")
	d := trackerDigestOf(body)
	originPuller := fakes.NewOriginPuller()
	originPuller.Put(d, body)

	cache := fakes.NewCache()
	h, _, _ := inflight.New(inflight.DefaultStalls(), nil).Start(d, ifaces.KindBlob, 0)
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	var successes, downstream int32

	runOriginPull(context.Background(), originPuller, cache, nil, logger, h, "registry.example.com", "library/test", d, ifaces.KindBlob, time.Minute,
		func(context.Context, digest.Digest) bool { return false },
		func(string, int64) { atomic.AddInt32(&successes, 1) },
		func(string, string) { atomic.AddInt32(&downstream, 1) },
		leaseMetricHooks{},
	)

	if got := atomic.LoadInt32(&successes); got != 0 {
		t.Fatalf("success calls = %d, want 0 when mark-present fails", got)
	}

	if got := atomic.LoadInt32(&downstream); got != 1 {
		t.Fatalf("downstream failures = %d, want 1", got)
	}

	if ok, err := cache.Has(context.Background(), d); err != nil || !ok {
		t.Fatalf("cache.Has after commit = %v, %v; want true, nil", ok, err)
	}
}

// A node at its concurrent-pull ceiling accepts further digests into a bounded
// backlog rather than declining them. Declining would send the requester to
// another chair, and at cold start that chair fetches the same layer from the
// origin, so the ceiling has to throttle this node's pulls without widening the
// set of nodes pulling. Only once admission is exhausted does the pump decline.
func TestPullerPumpQueuesAtCeilingThenDeclines(t *testing.T) {
	originPuller := newBlockingOriginPuller()
	cache := fakes.NewCache()
	gate := newPullerPumpGate()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	const maxConcurrentPulls = 1

	pump := newPullerPump(
		inflight.New(inflight.DefaultStalls(), nil),
		originPuller,
		cache,
		nil,
		logger,
		gate,
		maxConcurrentPulls,
		0,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) {},
		func(string, string) {},
		leaseMetricHooks{},
		pumpMetricHooks{},
	)

	digestFor := func(i int) digest.Digest {
		return trackerDigestOf([]byte{byte(i)})
	}

	admission := maxConcurrentPulls * pullAdmissionMultiplier

	for i := range admission {
		res := pump(context.Background(), "registry.example.com", "library/test", digestFor(i), ifaces.KindBlob)
		if res.Status != coord.PumpStarted {
			t.Fatalf("admitted request %d status = %v, want PumpStarted", i, res.Status)
		}
	}

	select {
	case <-originPuller.started:
	case <-time.After(time.Second):
		t.Fatal("first origin pull did not start")
	}

	// The ceiling still throttles: only one of the admitted digests is fetching.
	if got := originPuller.starts.Load(); got != maxConcurrentPulls {
		t.Fatalf("concurrent origin pulls = %d, want %d", got, maxConcurrentPulls)
	}

	overflow := pump(context.Background(), "registry.example.com", "library/test", digestFor(admission), ifaces.KindBlob)
	if overflow.Status != coord.PumpDeclined {
		t.Fatalf("overflow status = %v, want PumpDeclined", overflow.Status)
	}

	if overflow.DeclineReason != coord.DeclineReasonAdmissionFull {
		t.Fatalf("overflow reason = %q, want %q", overflow.DeclineReason, coord.DeclineReasonAdmissionFull)
	}

	if ok, err := cache.Has(context.Background(), digestFor(admission)); err != nil || ok {
		t.Fatalf("cache.Has for declined digest = %v, %v; want false, nil", ok, err)
	}

	// Draining the running pull lets the queued ones through: every admitted
	// digest reaches the origin rather than being dropped.
	close(originPuller.release)
	gate.Wait()

	if got := originPuller.starts.Load(); got != int64(admission) {
		t.Fatalf("total origin pulls = %d, want %d", got, admission)
	}
}

func TestPullerPumpReportsCommittedContent(t *testing.T) {
	body := []byte(`{"schemaVersion":2}`)
	d := trackerDigestOf(body)
	originPuller := &authorizationRecordingOriginPuller{body: body, seen: make(chan string, 1)}
	cache := fakes.NewCache()
	gate := newPullerPumpGate()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	type committedContent struct {
		registry   string
		repository string
		digest     digest.Digest
		kind       ifaces.OriginRefKind
	}

	committed := make(chan committedContent, 1)
	pump := newPullerPump(
		inflight.New(inflight.DefaultStalls(), nil),
		originPuller,
		cache,
		nil,
		logger,
		gate,
		1,
		0,
		func(context.Context, digest.Digest) bool { return true },
		nil,
		nil,
		leaseMetricHooks{},
		pumpMetricHooks{OnContentReady: func(_ context.Context, registry, repository string, gotDigest digest.Digest, kind ifaces.OriginRefKind) {
			committed <- committedContent{registry: registry, repository: repository, digest: gotDigest, kind: kind}
		}},
	)

	result := pump(context.Background(), "app.azurecr.io", "team/app", d, ifaces.KindManifest)
	if result.Status != coord.PumpStarted {
		t.Fatalf("status = %v, want PumpStarted", result.Status)
	}

	gate.Wait()

	select {
	case got := <-committed:
		if got.registry != "app.azurecr.io" || got.repository != "team/app" || got.digest != d || got.kind != ifaces.KindManifest {
			t.Fatalf("committed content = %+v, want manifest %s from app.azurecr.io/team/app", got, d)
		}
	default:
		t.Fatal("committed content hook was not called")
	}
}

func TestPullerPumpRetainsDelegatedAuthorizationForBackgroundPull(t *testing.T) {
	body := []byte("delegated background pull")
	d := trackerDigestOf(body)
	originPuller := &authorizationRecordingOriginPuller{body: body, seen: make(chan string, 1)}
	cache := fakes.NewCache()
	gate := newPullerPumpGate()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	neg := negcache.New(negcache.Options{})
	neg.RecordFailure(d, ifaces.FailureAuth)

	pump := newPullerPump(
		inflight.New(inflight.DefaultStalls(), nil),
		originPuller,
		cache,
		neg,
		logger,
		gate,
		1,
		0,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) {},
		func(string, string) {},
		leaseMetricHooks{},
		pumpMetricHooks{},
	)

	ctx := registryauth.WithAuthorization(context.Background(), "Bearer requester-token")

	res := pump(ctx, "registry.example.com", "library/test", d, ifaces.KindBlob)
	if res.Status != coord.PumpStarted {
		t.Fatalf("status = %v, want PumpStarted", res.Status)
	}

	select {
	case got := <-originPuller.seen:
		if got != "Bearer requester-token" {
			t.Fatalf("origin authorization = %q, want requester token", got)
		}
	case <-time.After(time.Second):
		t.Fatal("background origin pull did not start")
	}

	gate.Wait()

	if _, ok := neg.Lookup(d); ok {
		t.Fatal("successful delegated pull did not clear prior auth cooldown")
	}
}

func TestPullerPumpDoesNotCacheDelegatedOriginFailure(t *testing.T) {
	d := trackerDigestOf([]byte("missing delegated content"))
	originPuller := fakes.NewOriginPuller()
	cache := fakes.NewCache()
	gate := newPullerPumpGate()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	neg := negcache.New(negcache.Options{})

	pump := newPullerPump(
		inflight.New(inflight.DefaultStalls(), nil),
		originPuller,
		cache,
		neg,
		logger,
		gate,
		1,
		0,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) {},
		func(string, string) {},
		leaseMetricHooks{},
		pumpMetricHooks{},
	)

	ctx := registryauth.WithAuthorization(context.Background(), "Bearer requester-token")

	res := pump(ctx, "registry.example.com", "library/test", d, ifaces.KindBlob)
	if res.Status != coord.PumpStarted {
		t.Fatalf("status = %v, want PumpStarted", res.Status)
	}

	gate.Wait()

	if _, ok := neg.Lookup(d); ok {
		t.Fatal("delegated origin failure poisoned shared negative cache")
	}
}

// TestPullerPumpSameDigestPiggybacksWhenSaturated proves the fanout bound does
// not starve same-digest dedup: while one pull of d holds the only concurrency
// slot, a second please_pull for the SAME d must report AlreadyPulling (ride
// the in-flight pull) rather than Declined. Gating a piggybacking request on
// the concurrent-pull ceiling would wrongly shed load that starts no new work,
// and the peek-before-claim ordering must not leave a phantom inflight entry.
func TestPullerPumpSameDigestPiggybacksWhenSaturated(t *testing.T) {
	d := trackerDigestOf([]byte("popular"))
	originPuller := newBlockingOriginPuller()
	cache := fakes.NewCache()
	gate := newPullerPumpGate()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	pump := newPullerPump(
		inflight.New(inflight.DefaultStalls(), nil),
		originPuller,
		cache,
		nil,
		logger,
		gate,
		1,
		0,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) {},
		func(string, string) {},
		leaseMetricHooks{},
		pumpMetricHooks{},
	)

	first := pump(context.Background(), "registry.example.com", "library/test", d, ifaces.KindBlob)
	if first.Status != coord.PumpStarted {
		t.Fatalf("first status = %v, want PumpStarted", first.Status)
	}

	select {
	case <-originPuller.started:
	case <-time.After(time.Second):
		t.Fatal("first origin pull did not start")
	}

	// Saturated (the only slot is held by the in-flight pull of d), but a
	// second request for the SAME digest must piggyback, not be declined.
	second := pump(context.Background(), "registry.example.com", "library/test", d, ifaces.KindBlob)
	if second.Status != coord.PumpAlreadyPulling {
		t.Fatalf("second status = %v, want PumpAlreadyPulling", second.Status)
	}

	if second.StartedAt.IsZero() {
		t.Fatal("AlreadyPulling result missing StartedAt")
	}

	close(originPuller.release)
	gate.Wait()

	// The blocking puller signals started exactly once per Pull invocation
	// (buffered, cap 1). We drained the first signal above; once every pull
	// goroutine has finished, an empty buffer proves the piggybacking second
	// call spawned no new origin pull (and left no phantom inflight entry).
	if n := len(originPuller.started); n != 0 {
		t.Fatalf("a second origin pull started (started buffer = %d); want piggyback with no new pull", n)
	}
}

func TestPullerPumpCachedDigestReadvertisesOnce(t *testing.T) {
	body := []byte("already cached")
	d := trackerDigestOf(body)
	originPuller := fakes.NewOriginPuller()
	cache := fakes.NewCache()
	cache.Put(d, body)

	gate := newPullerPumpGate()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	started := make(chan struct{})
	release := make(chan struct{})

	var advertiseCalls atomic.Int32

	pump := newPullerPump(
		inflight.New(inflight.DefaultStalls(), nil),
		originPuller,
		cache,
		nil,
		logger,
		gate,
		1,
		0,
		func(context.Context, digest.Digest) bool {
			if advertiseCalls.Add(1) == 1 {
				close(started)
			}

			<-release

			return true
		},
		func(string, int64) {},
		func(string, string) {},
		leaseMetricHooks{},
		pumpMetricHooks{},
	)

	first := pump(context.Background(), "registry.example.com", "library/test", d, ifaces.KindBlob)
	if first.Status != coord.PumpAlreadyPulling {
		t.Fatalf("first status = %v, want PumpAlreadyPulling", first.Status)
	}

	<-started

	for range 10 {
		result := pump(context.Background(), "registry.example.com", "library/test", d, ifaces.KindBlob)
		if result.Status != coord.PumpAlreadyPulling {
			t.Fatalf("cached status = %v, want PumpAlreadyPulling", result.Status)
		}
	}

	close(release)
	gate.Wait()

	if got := advertiseCalls.Load(); got != 1 {
		t.Fatalf("advertise calls = %d, want 1", got)
	}

	if got := originPuller.PullCount(d); got != 0 {
		t.Fatalf("origin pulls = %d, want 0", got)
	}
}

func TestPullerPumpDeclinesWhenContextCanceled(t *testing.T) {
	d := trackerDigestOf([]byte("canceled"))
	originPuller := fakes.NewOriginPuller()
	cache := contextAwareCache{}
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	var starts int32

	pump := newPullerPump(
		inflight.New(inflight.DefaultStalls(), nil),
		originPuller,
		cache,
		nil,
		logger,
		nil,
		1,
		0,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) { atomic.AddInt32(&starts, 1) },
		func(string, string) {},
		leaseMetricHooks{},
		pumpMetricHooks{},
	)

	ctx, cancel := context.WithCancel(context.Background())
	cancel()

	res := pump(ctx, "registry.example.com", "library/test", d, ifaces.KindBlob)
	if res.Status != coord.PumpDeclined {
		t.Fatalf("status = %v, want PumpDeclined", res.Status)
	}

	if res.DeclineReason != coord.DeclineReasonRequestGone {
		t.Fatalf("reason = %q, want %q", res.DeclineReason, coord.DeclineReasonRequestGone)
	}

	if got := atomic.LoadInt32(&starts); got != 0 {
		t.Fatalf("origin pulls started after canceled context = %d, want 0", got)
	}
}

func TestPullerPumpStopsAcceptingBeforeWait(t *testing.T) {
	body := []byte("late-please-pull")
	d := trackerDigestOf(body)
	originPuller := fakes.NewOriginPuller()
	originPuller.Put(d, body)

	cache := fakes.NewCache()
	gate := newPullerPumpGate()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	var starts int32

	pump := newPullerPump(
		inflight.New(inflight.DefaultStalls(), nil),
		originPuller,
		cache,
		nil,
		logger,
		gate,
		1,
		0,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) { atomic.AddInt32(&starts, 1) },
		func(string, string) {},
		leaseMetricHooks{},
		pumpMetricHooks{},
	)

	gate.StopAccepting()
	gate.Wait()

	res := pump(context.Background(), "registry.example.com", "library/test", d, ifaces.KindBlob)
	if res.Status != coord.PumpDeclined {
		t.Fatalf("status = %v, want PumpDeclined after gate closed", res.Status)
	}

	if res.DeclineReason != coord.DeclineReasonGateClosed {
		t.Fatalf("reason = %q, want %q", res.DeclineReason, coord.DeclineReasonGateClosed)
	}

	gate.Wait()

	if got := atomic.LoadInt32(&starts); got != 0 {
		t.Fatalf("origin pulls started after gate closed = %d, want 0", got)
	}

	if ok, err := cache.Has(context.Background(), d); err != nil || ok {
		t.Fatalf("cache.Has after declined pump = %v, %v; want false, nil", ok, err)
	}
}

// TestPullerPumpDeclinesLateCallWhileShutdownWaits exercises the original race
// the gate was added to close: one origin pull is in flight (gate counter > 0),
// graceful shutdown calls StopAccepting then parks in Wait, and a late
// please_pull lands while Wait is still blocked. The late call must be declined
// without starting new work and without panicking, and Wait must return only
// after the in-flight pull releases its handle.
func TestPullerPumpDeclinesLateCallWhileShutdownWaits(t *testing.T) {
	body := []byte("late-please-pull-during-wait")
	d := trackerDigestOf(body)
	originPuller := fakes.NewOriginPuller()
	originPuller.Put(d, body)

	cache := fakes.NewCache()
	gate := newPullerPumpGate()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))

	var starts int32

	pump := newPullerPump(
		inflight.New(inflight.DefaultStalls(), nil),
		originPuller,
		cache,
		nil,
		logger,
		gate,
		1,
		0,
		func(context.Context, digest.Digest) bool { return true },
		func(string, int64) { atomic.AddInt32(&starts, 1) },
		func(string, string) {},
		leaseMetricHooks{},
		pumpMetricHooks{},
	)

	// Simulate one origin pull already in flight: the counter is > 0, exactly
	// as it is after a please_pull spawned runOriginPull but before that
	// goroutine called Done.
	if !gate.TryAdd() {
		t.Fatal("TryAdd on a fresh gate = false, want true")
	}

	// Shutdown stops accepting, signals once that happened, then parks in Wait
	// until the in-flight pull releases. Gating the late call on stopped keeps
	// the test deterministic while still modeling shutdown's StopAccepting+Wait
	// ordering (StopAccepting always precedes Wait in gracefulShutdown).
	stopped := make(chan struct{})
	waitReturned := make(chan struct{})

	go func() {
		gate.StopAccepting()
		close(stopped)
		gate.Wait()
		close(waitReturned)
	}()

	<-stopped

	// The late please_pull arrives while Wait is blocked on the in-flight pull.
	res := pump(context.Background(), "registry.example.com", "library/test", d, ifaces.KindBlob)
	if res.Status != coord.PumpDeclined {
		t.Fatalf("late pump status = %v, want PumpDeclined while shutting down", res.Status)
	}

	// Releasing the in-flight pull is the only thing that may unblock Wait; if
	// the late call had leaked a counter this would never close.
	gate.Done()
	<-waitReturned

	if got := atomic.LoadInt32(&starts); got != 0 {
		t.Fatalf("origin pulls started after gate closed = %d, want 0", got)
	}

	if ok, err := cache.Has(context.Background(), d); err != nil || ok {
		t.Fatalf("cache.Has after declined pump = %v, %v; want false, nil", ok, err)
	}
}
