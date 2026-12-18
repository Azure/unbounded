// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package transfer is the peer-facing OCI endpoint other Gantry agents pull
// from. It binds `:5001` over HTTP/2 cleartext (h2c) because NetworkPolicy
// restricts the port to inter-node traffic and TLS termination would
// duplicate the libp2p Noise security that Gantry already does for
// coordination RPCs.
//
// Design (architecture.md the API contract):
//
// - Same OCI URL shape as the mirror: `/v2/<repo>/blobs/<digest>` and
// `/v2/<repo>/manifests/<digest>`. Tag-shaped manifest requests at this
// endpoint return **404 unconditionally** - peers must already know the
// digest (the tag-resolution path runs through the mirror, not
// here).
// - Requires `Gantry-Mirrored: 1` request header. Without the header the
// server returns 400. With the header, the response semantics are:
// **serve from the local store or return 404**. No DHT lookup, no
// HRW probe, no `please_pull`, no origin contact. The header is the
// loop-breaker that prevents two agents from recursing into each
// other's miss paths.
// - `Range: bytes=N-M` returns `206 Partial Content` with the correct
// `Content-Range`. Resumable peer callers use this to continue a live stream
// from another provider without retransmitting the verified prefix; the
// contract is preserved for v2 striping.
// - Metric `p2p_peer_serve_total` is bumped per served body - not
// `p2p_cache_hit_total`, so cluster scrapes distinguish containerd-
// facing hits from peer-facing serves.
package transfer

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"strconv"
	"strings"
	"time"

	"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp"

	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/httprange"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
	"github.com/Azure/unbounded/cmd/gantry/internal/manifest"
	"github.com/Azure/unbounded/cmd/gantry/internal/oci"
	"github.com/Azure/unbounded/cmd/gantry/internal/streamcopy"
	"github.com/Azure/unbounded/cmd/gantry/internal/tracing"
)

// MirroredHeader is the OCI-extension header peers MUST include on every
// transfer-endpoint request. It is the loop-breaker described in the design doc.
const MirroredHeader = "Gantry-Mirrored"

const manifestContentTypePrefixSize = 4 * 1024

// Server serves peer-fetch requests from the local content store.
type Server struct {
	store              ifaces.LocalContentStore
	describer          Describer
	logger             *slog.Logger
	metrics            metricsHooks
	firstWriteObserver func(digest.Digest) func()
	// serveSem, when non-nil, caps concurrent blob-body serves. A full
	// channel means the server is at capacity and further blob GETs are
	// shed with 429 so the requester re-discovers another provider.
	serveSem chan struct{}
	// rangeSem, when non-nil, admits small bounded ranges independently of
	// serveSem so index reads are never queued behind bulk layer streams.
	rangeSem chan struct{}
	// ranges, when set, answers range requests for blobs this node has only
	// partially fetched. Without it a peer cannot serve any part of a layer
	// until it holds all of it, which is why a cold image has no peer source.
	ranges RangeSource
}

// RangeSource serves byte ranges of blobs that are not present in full.
type RangeSource interface {
	OpenRange(ctx context.Context, d digest.Digest, requested httprange.Range) (io.ReadCloser, int64, error)
}

// fastRangeMaxBytes bounds the range lane. Anything larger is a bulk transfer
// wearing a Range header and stays on the blob cap.
const fastRangeMaxBytes = 1 << 20

// Describer is an optional capability that callers (typically the
// containerdstore.Store) may implement to surface cached media-type
// metadata for a digest. The transfer endpoint uses it to set a
// correct manifest Content-Type instead of falling back to
// application/octet-stream - per "Descriptor and media-type
// handling": "Do not serve manifest digests with a generic content
// type unless existing containerd/client behavior proves it is safe."
//
// An empty return value means "unknown"; callers MUST fall back to
// the kind-based default rather than treating it as an error.
type Describer interface {
	LookupMediaType(d digest.Digest) string
}

type metricsHooks struct {
	onPeerServe      func()
	onPeerMiss       func()
	onPeerServeBytes func(kind string, bytes int64)
}

// Option configures a Server.
type Option func(*Server)

// WithLogger plumbs a structured logger.
func WithLogger(l *slog.Logger) Option {
	return func(s *Server) {
		if l != nil {
			s.logger = l.With(slog.String("subsystem", "transfer"))
		}
	}
}

// WithMetrics registers metric callbacks.
func WithMetrics(onPeerServe, onPeerMiss func()) Option {
	return func(s *Server) {
		s.metrics = metricsHooks{onPeerServe: onPeerServe, onPeerMiss: onPeerMiss}
	}
}

// WithByteMetrics registers a callback for bytes actually transmitted to peer
// agents. HEAD requests emit no bytes, and Range requests count only the range
// body sent on the wire.
func WithByteMetrics(onPeerServeBytes func(kind string, bytes int64)) Option {
	return func(s *Server) {
		s.metrics.onPeerServeBytes = onPeerServeBytes
	}
}

// WithFirstWriteObserver selects complete local blobs for observation. A non-nil
// callback runs after the first positive body write of the selected response.
func WithFirstWriteObserver(selectBlob func(digest.Digest) func()) Option {
	return func(s *Server) { s.firstWriteObserver = selectBlob }
}

// WithDescriber registers an optional media-type lookup for cached
// digests. Wire this with the containerdstore.Store so manifest
// responses carry the correct OCI/Docker media type instead of
// application/octet-stream.
func WithDescriber(d Describer) Option {
	return func(s *Server) {
		s.describer = d
	}
}

// WithMaxConcurrentServes caps concurrent peer blob-body serves. When the cap
// is reached, further blob GETs receive 429 Too Many Requests with a
// Retry-After hint so the requester re-selects another provider instead of
// queueing behind a saturated seed. That load-shedding is what lets the first
// finishers complete early and seed the swarm (the cascade). n <= 0 means
// unlimited. HEAD requests and manifest serves are never capped: they are
// cheap and are needed for discovery and verification.
func WithMaxConcurrentServes(n int) Option {
	return func(s *Server) {
		if n > 0 {
			s.serveSem = make(chan struct{}, n)
		}
	}
}

// WithMaxConcurrentRangeServes caps concurrent serves of small, explicitly
// bounded ranges separately from full-blob streams. Artifact Streaming issues
// these for OverlayBD index reads: they are tiny and latency-critical, so the
// per-stream bandwidth guard that WithMaxConcurrentServes exists to provide is
// the wrong control for them. n <= 0 leaves small ranges on the blob cap.
func WithMaxConcurrentRangeServes(n int) Option {
	return func(s *Server) {
		if n > 0 {
			s.rangeSem = make(chan struct{}, n)
		}
	}
}

// WithRangeSource lets the server answer Range requests for blobs it holds
// only partially, so cached OverlayBD index reads become peer-servable.
func WithRangeSource(rs RangeSource) Option {
	return func(s *Server) {
		s.ranges = rs
	}
}

// New builds a Server bound to the given local content store.
func New(store ifaces.LocalContentStore, opts ...Option) *Server {
	s := &Server{
		store:  store,
		logger: slog.Default().With(slog.String("subsystem", "transfer")),
	}
	for _, opt := range opts {
		opt(s)
	}

	return s
}

// Handler returns the HTTP handler. Callers wrap it with h2c via
// ListenAndServe or use it directly (e.g., httptest in unit tests, where
// HTTP/1.1 is sufficient because no client uses Range over multiplexed
// streams).
// Handler returns the peer-facing http.Handler.
//
// Wrapping the mux in otelhttp makes this node a link in the requester's
// trace rather than a dead end: the requesting agent's transfer client
// injects traceparent, and the propagator here extracts it so the serve span
// becomes a child of the requester's fetch span. A swarm-wide cascade then
// renders as one trace with one span per seeding hop.
func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/healthz", s.handleHealthz)
	mux.HandleFunc("/v2/", s.handleV2)
	mux.HandleFunc("/v2", s.handleV2)

	// /healthz is filtered out of spans for the same reason the mirror filters
	// it: kubelet probe traffic would dominate the trace and the collector.
	return otelhttp.NewHandler(
		mux,
		"gantry.transfer",
		otelhttp.WithTracerProvider(tracing.Provider()),
		otelhttp.WithSpanNameFormatter(transferSpanName),
		otelhttp.WithFilter(isTransferTraceRequest),
	)
}

// isTransferTraceRequest reports whether a peer-facing request should produce a
// span. otelhttp runs filters before extracting the traceparent, so a filtered
// request neither spans nor continues an inbound trace.
func isTransferTraceRequest(r *http.Request) bool {
	return r.URL.Path != "/healthz"
}

// transferSpanName names peer-serve spans after the operation instead of the
// digest-addressed URL, so a viewer aggregates layers into one row.
func transferSpanName(_ string, r *http.Request) string {
	if r.Method == http.MethodHead {
		return "gantry.transfer.head"
	}

	return "gantry.transfer.serve"
}

func (s *Server) handleHealthz(w http.ResponseWriter, _ *http.Request) {
	w.WriteHeader(http.StatusOK)
	_, _ = io.WriteString(w, "ok") //nolint:errcheck // best-effort write
}

func (s *Server) handleV2(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Docker-Distribution-API-Version", "registry/2.0")

	path := r.URL.Path
	if path == "/v2/" || path == "/v2" {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusOK)
		_, _ = io.WriteString(w, `{}`) //nolint:errcheck // best-effort write

		return
	}

	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		w.Header().Set("Allow", "GET, HEAD")
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)

		return
	}

	if r.Header.Get(MirroredHeader) != "1" {
		http.Error(w, "missing Gantry-Mirrored header", http.StatusBadRequest)
		return
	}

	_, kind, ref, ok := oci.ParseV2Path(path)
	if !ok {
		http.NotFound(w, r)
		return
	}

	if !strings.HasPrefix(ref, "sha256:") {
		// Tag at peer endpoint -> 404 unconditionally (the design doc).
		http.NotFound(w, r)
		return
	}

	d, err := digest.Parse(ref)
	if err != nil {
		http.Error(w, "invalid digest", http.StatusBadRequest)
		return
	}

	s.serveDigest(w, r, d, kind)
}

func (s *Server) serveDigest(w http.ResponseWriter, r *http.Request, d digest.Digest, kind ifaces.OriginRefKind) {
	rc, size, err := s.openBlob(r.Context(), d)
	if err != nil {
		var enf *ifaces.ErrNotFound
		if errors.As(err, &enf) {
			if s.serveCachedRange(w, r, d, kind) {
				return
			}

			if s.metrics.onPeerMiss != nil {
				s.metrics.onPeerMiss()
			}

			http.NotFound(w, r)

			return
		}

		var eun *ifaces.ErrUnavailable
		if errors.As(err, &eun) {
			// + containerd unavailable is
			// NOT a content-absence signal. Return 503 so the
			// peer treats this node as temporarily down (and tries
			// the next provider / falls through to cold-start)
			// instead of caching a false "this digest is missing"
			// belief in its stale-provider map.
			s.logger.Warn("transfer: backend unavailable",
				slog.String("digest", d.String()),
				slog.Any("err", err),
			)
			http.Error(w, "storage unavailable", http.StatusServiceUnavailable)

			return
		}

		s.logger.Warn("transfer: local store open error",
			slog.String("digest", d.String()),
			slog.Any("err", err),
		)
		http.Error(w, "local store error", http.StatusInternalServerError)

		return
	}

	defer func() { _ = rc.Close() }() //nolint:errcheck // best-effort close

	// A 429 must mean this digest is present but cannot be served yet.
	// Checking admission before opening content would turn a stale provider
	// into a false capacity signal and keep its requesters waiting.
	if r.Method == http.MethodGet && kind == ifaces.KindBlob {
		release, ok := s.tryAcquireServe(r.Header.Get("Range"))
		if !ok {
			w.Header().Set("Retry-After", "1")
			http.Error(w, "peer serving at capacity", http.StatusTooManyRequests)

			return
		}

		defer release()
	}

	contentReader := io.Reader(rc)
	mediaTypeHint := s.lookupMediaType(d)
	bodyContentType := ""

	if kind == ifaces.KindManifest && mediaTypeHint == "" {
		if readerAt, ok := rc.(io.ReaderAt); ok && size >= 0 {
			bodyContentType = manifest.DetectContentTypeFromReader(io.NewSectionReader(readerAt, 0, size))
		} else {
			buffered := bufio.NewReaderSize(rc, manifestContentTypePrefixSize)
			if peek, _ := buffered.Peek(manifestContentTypePrefixSize); len(peek) > 0 { //nolint:errcheck // best-effort sniff
				bodyContentType = manifest.DetectContentType(peek)
			}

			contentReader = buffered
		}
	}

	w.Header().Set("Docker-Content-Digest", d.String())
	w.Header().Set("Content-Type", contentTypeFor(kind, mediaTypeHint, bodyContentType))
	w.Header().Set("Accept-Ranges", "bytes")

	rng := r.Header.Get("Range")
	if rng == "" {
		w.Header().Set("Content-Length", strconv.FormatInt(size, 10))
		w.WriteHeader(http.StatusOK)

		if r.Method == http.MethodHead {
			s.bumpServe()
			return
		}

		written, err := streamcopy.CopyN(s.bodyWriter(w, kind, d), contentReader, size)
		s.bumpServeBytes(kind, written)

		if err != nil {
			s.logger.Debug("transfer: copy failed", slog.Any("err", err))
		}

		s.bumpServe()

		return
	}

	start, end, ok := parseSingleRange(rng, size)
	if !ok {
		w.Header().Set("Content-Range", fmt.Sprintf("bytes */%d", size))
		http.Error(w, "invalid Range", http.StatusRequestedRangeNotSatisfiable)

		return
	}

	length := end - start + 1

	if r.Method == http.MethodHead {
		w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, end, size))
		w.Header().Set("Content-Length", strconv.FormatInt(length, 10))
		w.WriteHeader(http.StatusPartialContent)
		s.bumpServe()

		return
	}

	rs, isSeeker := rc.(io.ReadSeeker)
	if !isSeeker {
		// Fall back to discarding the unwanted prefix.
		if _, err := streamcopy.CopyN(io.Discard, contentReader, start); err != nil {
			s.logger.Warn("transfer: discard prefix failed", slog.Any("err", err))
			http.Error(w, "range positioning failed", http.StatusInternalServerError)

			return
		}
	} else if _, err := rs.Seek(start, io.SeekStart); err != nil {
		s.logger.Warn("transfer: seek failed", slog.Any("err", err))
		http.Error(w, "range positioning failed", http.StatusInternalServerError)

		return
	} else {
		contentReader = rs
	}

	w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, end, size))
	w.Header().Set("Content-Length", strconv.FormatInt(length, 10))
	w.WriteHeader(http.StatusPartialContent)

	written, err := streamcopy.CopyN(s.bodyWriter(w, kind, d), contentReader, length)
	s.bumpServeBytes(kind, written)

	if err != nil {
		s.logger.Debug("transfer: range copy failed", slog.Any("err", err))
	}

	s.bumpServe()
}

func (s *Server) bumpServe() {
	if s.metrics.onPeerServe != nil {
		s.metrics.onPeerServe()
	}
}

func (s *Server) bodyWriter(w io.Writer, kind ifaces.OriginRefKind, d digest.Digest) io.Writer {
	if s.firstWriteObserver != nil && kind == ifaces.KindBlob {
		if notify := s.firstWriteObserver(d); notify != nil {
			return &firstWriteObserver{Writer: w, notify: notify}
		}
	}

	return w
}

type firstWriteObserver struct {
	io.Writer
	notify func()
}

func (w *firstWriteObserver) Write(p []byte) (int, error) {
	n, err := w.Writer.Write(p)
	if n > 0 && w.notify != nil {
		w.notify()
		w.notify = nil
	}

	return n, err
}

// serveCachedRange answers an exact Range request from partially-held content.
// It reports whether it wrote a response.
func (s *Server) serveCachedRange(w http.ResponseWriter, r *http.Request, d digest.Digest, kind ifaces.OriginRefKind) bool {
	if s.ranges == nil || kind != ifaces.KindBlob {
		return false
	}

	requested, err := httprange.ParseExact(r.Header.Get("Range"))
	if err != nil {
		return false
	}

	body, total, err := s.ranges.OpenRange(r.Context(), d, requested)
	if err != nil {
		return false
	}

	defer func() { _ = body.Close() }() //nolint:errcheck // best-effort close

	// Admit only after confirming the interval exists, so a cache miss remains
	// a 404 even when the serving lane is saturated.
	if r.Method == http.MethodGet {
		release, ok := s.tryAcquireServe(r.Header.Get("Range"))
		if !ok {
			w.Header().Set("Retry-After", "1")
			http.Error(w, "peer serving at capacity", http.StatusTooManyRequests)

			return true
		}
		defer release()
	}

	w.Header().Set("Docker-Content-Digest", d.String())
	w.Header().Set("Content-Type", contentTypeFor(kind, s.lookupMediaType(d), ""))
	w.Header().Set("Accept-Ranges", "bytes")
	w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", requested.Start, requested.End, total))
	w.Header().Set("Content-Length", strconv.FormatInt(requested.Length(), 10))

	if r.Method == http.MethodHead {
		w.WriteHeader(http.StatusPartialContent)
		s.bumpServe()

		return true
	}

	w.WriteHeader(http.StatusPartialContent)

	written, err := streamcopy.CopyN(w, body, requested.Length())
	s.bumpServeBytes(kind, written)

	if err != nil {
		s.logger.Debug("transfer: cached range copy failed", slog.Any("err", err))
	}

	s.bumpServe()

	return true
}

func (s *Server) bumpServeBytes(kind ifaces.OriginRefKind, bytes int64) {
	if bytes <= 0 || s.metrics.onPeerServeBytes == nil {
		return
	}

	s.metrics.onPeerServeBytes(kind.MetricLabel(), bytes)
}

// tryAcquireServe reserves a serve slot without blocking. The returned release
// func MUST be called when the serve completes. ok is false when the server is
// already at the cap for the request's class; callers should shed the request
// (429) rather than block. When no cap applies, it always succeeds with a
// no-op release.
func (s *Server) tryAcquireServe(rangeHeader string) (release func(), ok bool) {
	sem := s.serveSem
	if s.rangeSem != nil && isFastRange(rangeHeader) {
		sem = s.rangeSem
	}

	if sem == nil {
		return func() {}, true
	}

	select {
	case sem <- struct{}{}:
		return func() { <-sem }, true
	default:
		return nil, false
	}
}

// isFastRange reports whether value is a single range with both bounds present
// and a length within fastRangeMaxBytes. Open-ended and suffix forms are
// excluded because their length is not knowable from the header alone, so an
// unbounded transfer cannot claim the range lane.
func isFastRange(value string) bool {
	spec, found := strings.CutPrefix(strings.TrimSpace(value), "bytes=")
	if !found || strings.Contains(spec, ",") {
		return false
	}

	first, last, found := strings.Cut(strings.TrimSpace(spec), "-")
	if !found {
		return false
	}

	start, err := strconv.ParseInt(strings.TrimSpace(first), 10, 64)
	if err != nil || start < 0 {
		return false
	}

	end, err := strconv.ParseInt(strings.TrimSpace(last), 10, 64)
	if err != nil || end < start {
		return false
	}

	return end-start+1 <= fastRangeMaxBytes
}

// lookupMediaType returns the describer's cached mediaType for d, or
// "" if no describer is wired or the index has no entry.
func (s *Server) lookupMediaType(d digest.Digest) string {
	if s.describer == nil {
		return ""
	}

	return s.describer.LookupMediaType(d)
}

// contentTypeFor selects the response Content-Type for a digest-keyed transfer
// response. The descriptor-index hint wins, followed by the stored manifest
// body's media type, then a kind-appropriate default.
func contentTypeFor(kind ifaces.OriginRefKind, hint, bodyContentType string) string {
	if hint != "" {
		return hint
	}

	if bodyContentType != "" {
		return bodyContentType
	}

	if kind == ifaces.KindManifest {
		return "application/vnd.oci.image.manifest.v1+json"
	}

	return "application/octet-stream"
}

// openBlob reads d from the local content store. ErrNotFound bubbles
// up unchanged so serveDigest returns 404; ErrUnavailable bubbles up
// so serveDigest returns 503. Any other error is returned as-is.
//
// Historical note: an earlier iteration of this server consulted an
// optional SecondaryBlobSource on local-store miss. In containerd-only
// mode the primary store IS the containerd content store, so the
// secondary hop was a redundant lookup of the same backend and has
// been removed (containerdstore.Store.Has/Open is now the single
// local-availability truth).
func (s *Server) openBlob(ctx context.Context, d digest.Digest) (io.ReadCloser, int64, error) {
	return s.store.Open(ctx, d)
}

// parseSingleRange parses an RFC 7233 single-range header like
// "bytes=0-499" or "bytes=500-" against a known total size. Multi-range
// requests are rejected (v1 callers don't use them).
func parseSingleRange(h string, size int64) (start, end int64, ok bool) {
	const prefix = "bytes="
	if !strings.HasPrefix(h, prefix) {
		return 0, 0, false
	}

	spec := h[len(prefix):]
	if strings.Contains(spec, ",") {
		return 0, 0, false
	}

	dash := strings.IndexByte(spec, '-')
	if dash < 0 {
		return 0, 0, false
	}

	startStr, endStr := spec[:dash], spec[dash+1:]
	if startStr == "" {
		// Suffix: bytes=-N
		n, err := strconv.ParseInt(endStr, 10, 64)
		if err != nil || n <= 0 || n > size {
			return 0, 0, false
		}

		return size - n, size - 1, true
	}

	s, err := strconv.ParseInt(startStr, 10, 64)
	if err != nil || s < 0 || s >= size {
		return 0, 0, false
	}

	if endStr == "" {
		return s, size - 1, true
	}

	e, err := strconv.ParseInt(endStr, 10, 64)
	if err != nil || e < s || e >= size {
		return 0, 0, false
	}

	return s, e, true
}

func newPeerServerProtocols() *http.Protocols {
	protocols := new(http.Protocols)
	protocols.SetHTTP1(true)
	protocols.SetUnencryptedHTTP2(true)

	return protocols
}

// ListenAndServe runs the transfer server with h2c support on addr.
// Returns a function that gracefully shuts the server down.
func (s *Server) ListenAndServe(addr string) (func(context.Context) error, error) {
	ln, err := net.Listen("tcp", addr)
	if err != nil {
		return nil, fmt.Errorf("transfer: listen %s: %w", addr, err)
	}

	srv := &http.Server{
		Handler:           s.Handler(),
		Protocols:         newPeerServerProtocols(),
		ReadHeaderTimeout: 5 * time.Second,
	}

	go func() {
		if err := srv.Serve(ln); err != nil && !errors.Is(err, http.ErrServerClosed) {
			slog.Default().Error("transfer: serve error", slog.Any("err", err))
		}
	}()

	return func(ctx context.Context) error {
		return srv.Shutdown(ctx)
	}, nil
}
