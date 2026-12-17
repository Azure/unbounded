// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package streaming

import (
	"context"
	"crypto/tls"
	"fmt"
	"io"
	"net"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/httprange"
	"github.com/Azure/unbounded/cmd/gantry/internal/streamcopy"
)

const (
	defaultOriginDialTimeout         = 30 * time.Second
	defaultOriginTLSHandshakeTimeout = 10 * time.Second
	defaultOriginIdleConnTimeout     = 90 * time.Second

	// Origin range reads are bounded separately from complete chair pulls so a
	// slow registry cannot starve them.
	maxConcurrentOriginReads    = 32
	originResponseHeaderTimeout = 30 * time.Second
)

// OriginStatusError reports a non-206 response from the signed origin.
type OriginStatusError struct {
	StatusCode int
	RetryAfter time.Duration
}

func (e *OriginStatusError) Error() string {
	return fmt.Sprintf("streaming origin returned HTTP %d", e.StatusCode)
}

// OriginClient fetches exact ranges from validated signed origin URLs and
// authenticated canonical OCI registry origins.
type OriginClient struct {
	hc          *http.Client
	authClient  *http.Client
	sem         chan struct{}
	credentials CredentialProvider
	tokens      *bearerTokenCache
	onLiveBytes func(int64)
	onActivity  func(int)
}

type OriginOption func(*OriginClient)

// WithOriginTransferMetrics observes actual range bytes and active origin reads.
func WithOriginTransferMetrics(bytes func(int64), activity func(int)) OriginOption {
	return func(client *OriginClient) { client.onLiveBytes, client.onActivity = bytes, activity }
}

// WithOriginCredentials enables registry authentication for canonical HTTPS
// streaming origins. Pre-signed URLs and plaintext HTTP endpoints never receive
// credentials.
func WithOriginCredentials(provider CredentialProvider) OriginOption {
	return func(client *OriginClient) { client.credentials = provider }
}

type redirectDigestContextKey struct{}

// NewOriginClient constructs a client with independent origin concurrency.
func NewOriginClient(policy URLPolicy, options ...OriginOption) *OriginClient {
	transport := &http.Transport{
		Proxy:                 http.ProxyFromEnvironment,
		DialContext:           (&net.Dialer{Timeout: defaultOriginDialTimeout, KeepAlive: 30 * time.Second}).DialContext,
		ForceAttemptHTTP2:     true,
		MaxIdleConns:          100,
		IdleConnTimeout:       defaultOriginIdleConnTimeout,
		TLSHandshakeTimeout:   defaultOriginTLSHandshakeTimeout,
		ExpectContinueTimeout: time.Second,
		ResponseHeaderTimeout: originResponseHeaderTimeout,
		TLSClientConfig:       &tls.Config{MinVersion: tls.VersionTLS12},
	}

	hc := &http.Client{
		Transport: transport,
		CheckRedirect: func(req *http.Request, via []*http.Request) error {
			if len(via) >= 5 {
				return fmt.Errorf("streaming origin: too many redirects")
			}

			redirected, err := ParseOriginURL(req.URL.String(), policy)
			if err != nil {
				return err
			}

			expected, ok := req.Context().Value(redirectDigestContextKey{}).(digest.Digest)
			if !ok || redirected.Digest != expected {
				return fmt.Errorf("streaming origin: redirect changed digest")
			}

			req.Header.Del("Authorization")
			req.Header.Del("Cookie")
			req.Header.Del("Proxy-Authorization")

			return nil
		},
	}

	authClient := &http.Client{
		Transport: transport,
		Timeout:   authHTTPTimeout,
		CheckRedirect: func(*http.Request, []*http.Request) error {
			return fmt.Errorf("streaming auth: redirects are not allowed")
		},
	}

	client := &OriginClient{
		hc:         hc,
		authClient: authClient,
		sem:        make(chan struct{}, maxConcurrentOriginReads),
		tokens:     newBearerTokenCache(),
	}
	for _, option := range options {
		option(client)
	}

	return client
}

// FetchRange fetches exactly requested from origin and returns the complete
// object size reported by Content-Range.
func (c *OriginClient) FetchRange(ctx context.Context, origin OriginURL, requested httprange.Range) (io.ReadCloser, int64, string, error) {
	if _, err := httprange.New(requested.Start, requested.End); err != nil {
		return nil, 0, "", err
	}

	select {
	case c.sem <- struct{}{}:
	case <-ctx.Done():
		return nil, 0, "", ctx.Err()
	}

	finish := streamcopy.BeginActivity(c.onActivity)
	release := func() { <-c.sem; finish() }

	ctx = context.WithValue(ctx, redirectDigestContextKey{}, origin.Digest)

	resp, err := c.doRangeRequest(ctx, origin, requested)
	if err != nil {
		release()

		return nil, 0, "", err
	}

	if resp.StatusCode != http.StatusPartialContent {
		retryAfter := parseRetryAfter(resp.Header.Get("Retry-After"), time.Now())
		_ = resp.Body.Close() //nolint:errcheck // best-effort close

		release()

		return nil, 0, "", &OriginStatusError{StatusCode: resp.StatusCode, RetryAfter: retryAfter}
	}

	if resp.ContentLength < 0 {
		_ = resp.Body.Close() //nolint:errcheck // best-effort close

		release()

		return nil, 0, "", fmt.Errorf("streaming origin response omitted Content-Length")
	}

	total, err := httprange.ValidateResponse(requested, resp.Header.Get("Content-Range"), resp.ContentLength)
	if err != nil {
		_ = resp.Body.Close() //nolint:errcheck // best-effort close

		release()

		return nil, 0, "", fmt.Errorf("streaming origin range response: %w", err)
	}

	body := streamcopy.Observe(&releaseReadCloser{ReadCloser: resp.Body, release: release}, c.onLiveBytes, finish)

	return body, total, resp.Header.Get("Content-Type"), nil
}

func (c *OriginClient) doRangeRequest(ctx context.Context, origin OriginURL, requested httprange.Range) (*http.Response, error) {
	build := func(authorization string) (*http.Request, error) {
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, origin.Raw, nil)
		if err != nil {
			return nil, fmt.Errorf("streaming origin request is invalid")
		}

		req.Header.Set("Accept", "application/octet-stream")
		req.Header.Set("Range", requested.HeaderValue())

		if authorization != "" {
			req.Header.Set("Authorization", authorization)
		}

		return req, nil
	}

	canAuth := origin.CanonicalRegistry != "" && strings.HasPrefix(strings.ToLower(origin.Raw), "https://")
	scopeKey := ""
	cachedTok := ""

	if canAuth && c.tokens != nil {
		scopeKey = canonicalScopeKey(origin.CanonicalRegistry, origin.Raw)
		cachedTok = c.tokens.get(scopeKey)
	}

	initialAuth := ""
	if cachedTok != "" {
		initialAuth = "Bearer " + cachedTok
	}

	req, err := build(initialAuth)
	if err != nil {
		return nil, err
	}

	resp, err := c.hc.Do(req)
	if err != nil {
		if ctxErr := ctx.Err(); ctxErr != nil {
			return nil, ctxErr
		}

		return nil, fmt.Errorf("streaming origin request failed")
	}

	if resp.StatusCode != http.StatusUnauthorized || !canAuth {
		return resp, nil
	}

	scheme, params, ok := parseAuthChallenge(resp.Header)
	if !ok {
		return resp, nil
	}

	_ = resp.Body.Close() //nolint:errcheck // best-effort close

	if cachedTok != "" && c.tokens != nil {
		c.tokens.evict(scopeKey, cachedTok)
	}

	switch scheme {
	case "bearer":
		challengeKey := origin.CanonicalRegistry + "|" + params["scope"]
		if params["scope"] == "" {
			challengeKey = scopeKey
		}

		if cachedTok != "" && c.tokens != nil && challengeKey != scopeKey {
			c.tokens.evict(challengeKey, cachedTok)
		}

		tok, err := c.tokens.getOrMint(ctx, challengeKey, func(mintCtx context.Context) (string, time.Duration, error) {
			return c.fetchBearerToken(mintCtx, origin.CanonicalRegistry, params)
		})
		if err != nil {
			return nil, err
		}

		if challengeKey != scopeKey {
			c.tokens.mu.Lock()
			if entry, exists := c.tokens.entries[challengeKey]; exists {
				c.tokens.entries[scopeKey] = entry
			}
			c.tokens.mu.Unlock()
		}

		retryReq, err := build("Bearer " + tok)
		if err != nil {
			return nil, err
		}

		retryResp, err := c.hc.Do(retryReq)
		if err != nil {
			if ctxErr := ctx.Err(); ctxErr != nil {
				return nil, ctxErr
			}

			return nil, fmt.Errorf("streaming origin request failed")
		}

		return retryResp, nil
	case "basic":
		if c.credentials == nil {
			return nil, &OriginStatusError{StatusCode: http.StatusUnauthorized}
		}

		username, password, err := c.credentials.Credentials(ctx, origin.CanonicalRegistry)
		if err != nil {
			return nil, err
		}

		if username == "" && password == "" {
			return nil, &OriginStatusError{StatusCode: http.StatusUnauthorized}
		}

		retryReq, err := build("")
		if err != nil {
			return nil, err
		}

		retryReq.SetBasicAuth(username, password)

		retryResp, err := c.hc.Do(retryReq)
		if err != nil {
			if ctxErr := ctx.Err(); ctxErr != nil {
				return nil, ctxErr
			}

			return nil, fmt.Errorf("streaming origin request failed")
		}

		return retryResp, nil
	default:
		return nil, &OriginStatusError{StatusCode: http.StatusUnauthorized}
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

type releaseReadCloser struct {
	io.ReadCloser
	release func()
	once    sync.Once
}

func (r *releaseReadCloser) Read(p []byte) (int, error) {
	n, err := r.ReadCloser.Read(p)
	if err != nil {
		r.once.Do(r.release)
	}

	return n, err
}

func (r *releaseReadCloser) Close() error {
	err := r.ReadCloser.Close()
	r.once.Do(r.release)

	return err
}
