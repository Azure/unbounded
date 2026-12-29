// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package transfer

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"

	"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp"

	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/httprange"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
	"github.com/Azure/unbounded/cmd/gantry/internal/oci"
	"github.com/Azure/unbounded/cmd/gantry/internal/registryauth"
	"github.com/Azure/unbounded/cmd/gantry/internal/streamcopy"
	"github.com/Azure/unbounded/cmd/gantry/internal/tracing"
)

// Client implements ifaces.PeerDialer over HTTP/2 cleartext (h2c).
// Reuse a single Client across all peers - the underlying http.Transport
// pools per-host connections internally.
type Client struct {
	// transport is the h2c transport hc reaches through its otelhttp wrapper.
	// Kept alongside hc because otelhttp stores its base in an unexported
	// field, so anything that needs to inspect the h2c tuning cannot reach it
	// through hc.Transport.
	transport http.RoundTripper
	hc        *http.Client
	// rangeHC carries FetchRangeFromPeer on its own transport, and therefore
	// its own h2 connections. Sharing hc would put latency-critical range
	// reads behind bulk layer streams on one connection, where they contend
	// for the same flow-control window and share its idle-ping fate.
	rangeHC     *http.Client
	onBytesRead func(kind string, bytes int64)
	onLiveBytes func(kind string, bytes int64)
	onActivity  func(kind string, delta int)
}

// peerMaxReadFrameSize pairs with streamcopy.BufferSize. Large peer response
// writes can then cross HTTP/2 in one frame instead of being split into the
// RFC-default 16 KiB frames. The value is within HTTP/2's 16 KiB-16 MiB range.
const (
	peerMaxReadFrameSize       = 1 << 20
	defaultRangeRequestTimeout = 10 * time.Second
)

// ClientOption tweaks Client construction.
type ClientOption func(*clientOptions)

type clientOptions struct {
	dialTimeout     time.Duration
	requestTimeout  time.Duration
	readIdleTimeout time.Duration
	onBytesRead     func(kind string, bytes int64)
	onLiveBytes     func(kind string, bytes int64)
	onActivity      func(kind string, delta int)
}

// WithDialTimeout sets the TCP dial timeout per peer.
func WithDialTimeout(d time.Duration) ClientOption {
	return func(o *clientOptions) { o.dialTimeout = d }
}

// WithRequestTimeout caps total time per bulk or metadata request.
// Exact-range requests use a separate, shorter timeout.
func WithRequestTimeout(d time.Duration) ClientOption {
	return func(o *clientOptions) { o.requestTimeout = d }
}

// WithReadIdleTimeout configures the h2 ping-based idle stall detector.
func WithReadIdleTimeout(d time.Duration) ClientOption {
	return func(o *clientOptions) { o.readIdleTimeout = d }
}

// WithClientByteMetrics registers a callback for bytes actually read from peer
// response bodies, including partial failed transfers and retries.
func WithClientByteMetrics(onBytesRead func(kind string, bytes int64)) ClientOption {
	return func(o *clientOptions) { o.onBytesRead = onBytesRead }
}

// WithClientTransferMetrics observes live received bytes and active peer GETs.
func WithClientTransferMetrics(bytes func(string, int64), activity func(string, int)) ClientOption {
	return func(o *clientOptions) { o.onLiveBytes, o.onActivity = bytes, activity }
}

// NewClient builds a Client tuned for peer fetches.
func NewClient(opts ...ClientOption) *Client {
	o := clientOptions{
		dialTimeout:     2 * time.Second,
		requestTimeout:  time.Hour,
		readIdleTimeout: 10 * time.Second,
	}
	for _, fn := range opts {
		fn(&o)
	}

	tr := newPeerTransport(o)

	return &Client{
		transport: tr,
		hc: &http.Client{
			// Keep peer fetches on the mirror request's cross-node trace.
			Transport: otelhttp.NewTransport(
				tr,
				otelhttp.WithTracerProvider(tracing.Provider()),
				otelhttp.WithSpanNameFormatter(peerSpanName),
			),
			Timeout: o.requestTimeout,
		},
		rangeHC: &http.Client{
			Transport: otelhttp.NewTransport(
				newPeerTransport(o),
				otelhttp.WithTracerProvider(tracing.Provider()),
				otelhttp.WithSpanNameFormatter(peerSpanName),
			),
			Timeout: defaultRangeRequestTimeout,
		},
		onBytesRead: o.onBytesRead,
		onLiveBytes: o.onLiveBytes, onActivity: o.onActivity,
	}
}

func newPeerTransport(o clientOptions) *http.Transport {
	protocols := new(http.Protocols)
	protocols.SetUnencryptedHTTP2(true)

	return &http.Transport{
		DialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
			d := &net.Dialer{Timeout: o.dialTimeout}
			return d.DialContext(ctx, network, addr)
		},
		Protocols: protocols,
		HTTP2: &http.HTTP2Config{
			SendPingTimeout:  o.readIdleTimeout,
			MaxReadFrameSize: peerMaxReadFrameSize,
		},
	}
}

// peerSpanName names peer-fetch spans after the operation, not the URL. The
// default names each span by the full URL, which given digest-addressed
// paths yields one distinct span name per layer and defeats aggregation.
func peerSpanName(_ string, r *http.Request) string {
	if r.Method == http.MethodHead {
		return "gantry.peer.head"
	}

	return "gantry.peer.fetch"
}

// HeadFromPeer implements ifaces.PeerMetadataDialer.
func (c *Client) HeadFromPeer(ctx context.Context, peerAddr string, ref ifaces.OriginRef) (int64, string, error) {
	if ref.Offset != 0 {
		return 0, "", fmt.Errorf("peer HEAD offset %d is non-zero", ref.Offset)
	}

	url, err := buildPeerURL(peerAddr, ref)
	if err != nil {
		return 0, "", err
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodHead, url, nil)
	if err != nil {
		return 0, "", err
	}

	req.Header.Set(MirroredHeader, "1")
	req.Header.Set("Accept", "*/*")

	if authorization := registryauth.Authorization(ctx); authorization != "" {
		req.Header.Set("Authorization", authorization)
	}

	req.URL.Scheme = "http"

	resp, err := c.hc.Do(req)
	if err != nil {
		return 0, "", fmt.Errorf("peer dial %s: %w", peerAddr, err)
	}

	_ = resp.Body.Close() //nolint:errcheck // HEAD response has no body

	switch resp.StatusCode {
	case http.StatusOK:
		return resp.ContentLength, resp.Header.Get("Content-Type"), nil
	case http.StatusNotFound:
		return 0, "", &ifaces.ErrNotFound{Digest: ref.Digest}
	default:
		retryAfter := parseRetryAfter(resp.Header.Get("Retry-After"), time.Now())

		return 0, "", &ifaces.ErrPeerHTTPStatus{PeerAddr: peerAddr, StatusCode: resp.StatusCode, RetryAfter: retryAfter}
	}
}

// FetchFromPeer implements ifaces.PeerDialer.
func (c *Client) FetchFromPeer(ctx context.Context, peerAddr string, ref ifaces.OriginRef) (io.ReadCloser, int64, string, error) {
	finish := streamcopy.BeginActivity(func(delta int) {
		if c.onActivity != nil {
			c.onActivity(ref.Kind.MetricLabel(), delta)
		}
	})

	handedOff := false
	defer func() {
		if !handedOff {
			finish()
		}
	}()

	if ref.Offset < 0 {
		return nil, 0, "", fmt.Errorf("peer fetch offset %d is negative", ref.Offset)
	}

	url, err := buildPeerURL(peerAddr, ref)
	if err != nil {
		return nil, 0, "", err
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return nil, 0, "", err
	}

	req.Header.Set(MirroredHeader, "1")
	req.Header.Set("Accept", "*/*")

	if ref.Offset > 0 {
		req.Header.Set("Range", fmt.Sprintf("bytes=%d-", ref.Offset))
	}

	if authorization := registryauth.Authorization(ctx); authorization != "" {
		req.Header.Set("Authorization", authorization)
	}
	// Force h2c - the http.Transport will negotiate over plaintext.
	req.URL.Scheme = "http"

	resp, err := c.hc.Do(req)
	if err != nil {
		return nil, 0, "", fmt.Errorf("peer dial %s: %w", peerAddr, err)
	}

	switch {
	case resp.StatusCode == http.StatusOK && ref.Offset == 0:
		handedOff = true
		return c.observedBody(resp, ref.Kind, finish), resp.ContentLength, resp.Header.Get("Content-Type"), nil
	case resp.StatusCode == http.StatusPartialContent && ref.Offset > 0:
		start, end, size, ok := parseContentRange(resp.Header.Get("Content-Range"))
		if !ok || start != ref.Offset || end < start || size <= end ||
			(resp.ContentLength >= 0 && resp.ContentLength != end-start+1) {
			_ = resp.Body.Close() //nolint:errcheck // best-effort body close

			return nil, 0, "", fmt.Errorf("peer %s returned invalid Content-Range %q for offset %d", peerAddr, resp.Header.Get("Content-Range"), ref.Offset)
		}

		handedOff = true

		return c.observedBody(resp, ref.Kind, finish), size, resp.Header.Get("Content-Type"), nil
	case resp.StatusCode == http.StatusNotFound:
		_ = resp.Body.Close() //nolint:errcheck // best-effort body close
		return nil, 0, "", &ifaces.ErrNotFound{Digest: ref.Digest}
	default:
		retryAfter := parseRetryAfter(resp.Header.Get("Retry-After"), time.Now())
		_ = resp.Body.Close() //nolint:errcheck // best-effort body close

		return nil, 0, "", &ifaces.ErrPeerHTTPStatus{PeerAddr: peerAddr, StatusCode: resp.StatusCode, RetryAfter: retryAfter}
	}
}

// FetchRangeFromPeer fetches one exact byte range from a peer holding a
// complete, committed blob. Registry authorization is deliberately not
// forwarded: digest and range are sufficient at the peer boundary.
func (c *Client) FetchRangeFromPeer(ctx context.Context, peerAddr string, d digest.Digest, requested httprange.Range) (io.ReadCloser, int64, string, error) {
	finish := streamcopy.BeginActivity(func(delta int) {
		if c.onActivity != nil {
			c.onActivity(ifaces.KindBlob.MetricLabel(), delta)
		}
	})

	handedOff := false
	defer func() {
		if !handedOff {
			finish()
		}
	}()

	if _, err := httprange.New(requested.Start, requested.End); err != nil {
		return nil, 0, "", err
	}

	url, err := buildPeerURL(peerAddr, ifaces.OriginRef{Digest: d, Kind: ifaces.KindBlob})
	if err != nil {
		return nil, 0, "", err
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return nil, 0, "", err
	}

	req.Header.Set(MirroredHeader, "1")
	req.Header.Set("Accept", "application/octet-stream")
	req.Header.Set("Range", requested.HeaderValue())
	req.URL.Scheme = "http"

	resp, err := c.rangeHC.Do(req)
	if err != nil {
		return nil, 0, "", fmt.Errorf("peer dial %s: %w", peerAddr, err)
	}

	switch resp.StatusCode {
	case http.StatusPartialContent:
		size, err := httprange.ValidateResponse(requested, resp.Header.Get("Content-Range"), resp.ContentLength)
		if err != nil {
			_ = resp.Body.Close() //nolint:errcheck // best-effort body close

			return nil, 0, "", &ifaces.ErrPeerProtocol{PeerAddr: peerAddr, Err: err}
		}

		handedOff = true

		return c.observedBody(resp, ifaces.KindBlob, finish), size, resp.Header.Get("Content-Type"), nil
	case http.StatusNotFound:
		_ = resp.Body.Close() //nolint:errcheck // best-effort body close

		return nil, 0, "", &ifaces.ErrNotFound{Digest: d}
	default:
		retryAfter := parseRetryAfter(resp.Header.Get("Retry-After"), time.Now())
		_ = resp.Body.Close() //nolint:errcheck // best-effort body close

		return nil, 0, "", &ifaces.ErrPeerHTTPStatus{PeerAddr: peerAddr, StatusCode: resp.StatusCode, RetryAfter: retryAfter}
	}
}

func parseRetryAfter(value string, now time.Time) time.Duration {
	if seconds, err := strconv.ParseInt(strings.TrimSpace(value), 10, 64); err == nil && seconds >= 0 {
		return time.Duration(seconds) * time.Second
	}

	when, err := http.ParseTime(value)
	if err != nil || !when.After(now) {
		return 0
	}

	return when.Sub(now)
}

func (c *Client) observedBody(resp *http.Response, kind ifaces.OriginRefKind, finish func()) io.ReadCloser {
	body := resp.Body

	if c.onBytesRead != nil {
		kindLabel := kind.MetricLabel()
		body = &countingReadCloser{
			ReadCloser: body,
			onFinish: func(bytes int64) {
				c.onBytesRead(kindLabel, bytes)
			},
		}
	}

	return streamcopy.Observe(body, func(n int64) {
		if c.onLiveBytes != nil {
			c.onLiveBytes(kind.MetricLabel(), n)
		}
	}, finish)
}

func parseContentRange(value string) (start, end, size int64, ok bool) {
	if !strings.HasPrefix(value, "bytes ") {
		return 0, 0, 0, false
	}

	rangeAndSize := strings.Split(strings.TrimPrefix(value, "bytes "), "/")
	if len(rangeAndSize) != 2 {
		return 0, 0, 0, false
	}

	bounds := strings.Split(rangeAndSize[0], "-")
	if len(bounds) != 2 {
		return 0, 0, 0, false
	}

	start, err := strconv.ParseInt(bounds[0], 10, 64)
	if err != nil {
		return 0, 0, 0, false
	}

	end, err = strconv.ParseInt(bounds[1], 10, 64)
	if err != nil {
		return 0, 0, 0, false
	}

	size, err = strconv.ParseInt(rangeAndSize[1], 10, 64)
	if err != nil {
		return 0, 0, 0, false
	}

	return start, end, size, true
}

type countingReadCloser struct {
	io.ReadCloser
	onFinish func(bytes int64)
	bytes    int64
	once     sync.Once
}

func (r *countingReadCloser) Read(p []byte) (int, error) {
	n, err := r.ReadCloser.Read(p)
	r.bytes += int64(n)

	if err != nil {
		r.finish()
	}

	return n, err
}

func (r *countingReadCloser) Close() error {
	err := r.ReadCloser.Close()
	r.finish()

	return err
}

func (r *countingReadCloser) finish() {
	r.once.Do(func() {
		if r.onFinish != nil && r.bytes > 0 {
			r.onFinish(r.bytes)
		}
	})
}

func buildPeerURL(peerAddr string, ref ifaces.OriginRef) (string, error) {
	if peerAddr == "" {
		return "", errors.New("empty peerAddr")
	}

	if ref.Digest.Algorithm() != digest.SHA256 {
		return "", fmt.Errorf("unsupported digest %s", ref.Digest.Algorithm())
	}

	kind := "blobs"
	if ref.Kind == ifaces.KindManifest {
		kind = "manifests"
	}

	repo := ref.Repository
	if repo == "" {
		// Peer endpoint doesn't actually use the repo path, but OCI URL
		// shape requires one. Use a valid placeholder so our own transfer
		// server's repository validation accepts the URL.
		repo = "gantry"
	} else if err := oci.ValidateRepositoryName(repo); err != nil {
		return "", err
	}
	// Construct: http://<peerAddr>/v2/<repo>/{manifests|blobs}/<digest>
	return "http://" + peerAddr + "/v2/" + repo + "/" + kind + "/" + ref.Digest.String(), nil
}

// Compile-time check.
var (
	_ ifaces.PeerDialer         = (*Client)(nil)
	_ ifaces.PeerMetadataDialer = (*Client)(nil)
)
