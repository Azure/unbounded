// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package streaming

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"strings"
	"sync"
	"time"

	dockerauth "github.com/containerd/containerd/v2/core/remotes/docker/auth"

	"github.com/Azure/unbounded/internal/registryauth"
)

const (
	acrRefreshUsername  = "00000000-0000-0000-0000-000000000000"
	acrTokenScope       = "https://containerregistry.azure.net/.default"
	maxTokenResponseLen = 64 << 10
	maxTokenCacheSize   = 256
	defaultBearerTTL    = 5 * time.Minute
	minBearerTTL        = 30 * time.Second
	maxBearerTTL        = 30 * time.Minute
	bearerExpirySkew    = 30 * time.Second
	minRefreshTTL       = time.Minute
	maxRefreshTTL       = 50 * time.Minute
	refreshExpirySkew   = 5 * time.Minute
	authHTTPTimeout     = 30 * time.Second

	defaultAuthorityHost = "https://login.microsoftonline.com/"
)

// CredentialProvider supplies Basic credentials for HTTPS OCI registry
// authentication challenges on canonical streaming origins. Returning empty
// username and password with a nil error selects anonymous Bearer exchange.
type CredentialProvider interface {
	Credentials(ctx context.Context, registry string) (username, password string, err error)
	Invalidate(registry, failedPassword string)
}

// StaticCredential holds explicit Basic credentials for one upstream registry.
type StaticCredential struct {
	Username string
	Password string
}

// CompositeCredentialProvider resolves credentials from explicit per-registry
// credentials first, then from the first fallback that has some.
type CompositeCredentialProvider struct {
	static    map[string]StaticCredential
	fallbacks []CredentialProvider
}

// NewCompositeCredentialProvider builds a CredentialProvider that prefers
// static credentials_path entries over fallbacks. Nil fallbacks are ignored.
func NewCompositeCredentialProvider(static map[string]StaticCredential, fallbacks ...CredentialProvider) *CompositeCredentialProvider {
	copied := make(map[string]StaticCredential, len(static))
	for host, cred := range static {
		copied[strings.ToLower(strings.TrimSpace(host))] = cred
	}

	p := &CompositeCredentialProvider{static: copied}

	for _, fallback := range fallbacks {
		if fallback != nil {
			p.fallbacks = append(p.fallbacks, fallback)
		}
	}

	return p
}

func (p *CompositeCredentialProvider) Credentials(ctx context.Context, registry string) (string, string, error) {
	if p == nil {
		return "", "", nil
	}

	key := strings.ToLower(strings.TrimSpace(registry))
	if cred, ok := p.static[key]; ok {
		return cred.Username, cred.Password, nil
	}

	for _, fallback := range p.fallbacks {
		username, password, err := fallback.Credentials(ctx, key)
		if err != nil || username != "" || password != "" {
			return username, password, err
		}
	}

	return "", "", nil
}

func (p *CompositeCredentialProvider) Invalidate(registry, failedPassword string) {
	if p == nil {
		return
	}

	key := strings.ToLower(strings.TrimSpace(registry))
	if _, ok := p.static[key]; ok {
		return
	}

	for _, fallback := range p.fallbacks {
		fallback.Invalidate(key, failedPassword)
	}
}

// FederatedCredentials exchanges a Kubernetes projected ServiceAccount token
// for an in-memory ACR refresh token, through either Microsoft Entra ID (Azure
// Workload Identity) or the AKS identity-binding token proxy. Tokens are never
// written to disk.
type FederatedCredentials struct {
	registry      string
	clientID      string
	tenantID      string
	tokenPath     string
	tokenEndpoint string
	exchangeURL   string
	tokenClient   *http.Client
	acrClient     *http.Client
	now           func() time.Time

	mu           sync.Mutex
	refreshToken string
	expiresAt    time.Time
	inflight     *inflightRefresh
}

type inflightRefresh struct {
	done  chan struct{}
	token string
	err   error
}

// NewIdentityBindingCredentials validates cfg and creates an in-memory ACR
// credential provider backed by the projected ServiceAccount token at tokenPath.
func NewIdentityBindingCredentials(cfg registryauth.Config, tokenPath string) (*FederatedCredentials, error) {
	if err := cfg.Validate(); err != nil {
		return nil, fmt.Errorf("streaming identity-binding auth: %w", err)
	}

	if cfg.Mode != registryauth.IdentityBindingMode {
		return nil, fmt.Errorf("streaming identity-binding auth: unsupported mode %q", cfg.Mode)
	}

	tokenPath = strings.TrimSpace(tokenPath)
	if tokenPath == "" {
		return nil, errors.New("streaming identity-binding auth: token path is required")
	}

	caPool := x509.NewCertPool()
	if !caPool.AppendCertsFromPEM([]byte(cfg.CACert)) {
		return nil, errors.New("streaming identity-binding auth: invalid proxy CA certificate")
	}

	proxyTransport := &http.Transport{
		Proxy: nil,
		DialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
			_, port, err := net.SplitHostPort(addr)
			if err != nil {
				return nil, fmt.Errorf("parse proxy address: %w", err)
			}

			dialer := &net.Dialer{Timeout: defaultOriginDialTimeout, KeepAlive: 30 * time.Second}

			return dialer.DialContext(ctx, network, net.JoinHostPort(cfg.ProxyAddress, port))
		},
		ForceAttemptHTTP2:     true,
		MaxIdleConns:          16,
		IdleConnTimeout:       defaultOriginIdleConnTimeout,
		TLSHandshakeTimeout:   defaultOriginTLSHandshakeTimeout,
		ResponseHeaderTimeout: originResponseHeaderTimeout,
		TLSClientConfig: &tls.Config{
			MinVersion: tls.VersionTLS12,
			ServerName: cfg.SNIName,
			RootCAs:    caPool,
		},
	}

	return &FederatedCredentials{
		registry:      cfg.Registry,
		clientID:      cfg.ClientID,
		tenantID:      cfg.TenantID,
		tokenPath:     tokenPath,
		tokenEndpoint: "https://" + cfg.SNIName,
		exchangeURL:   "https://" + strings.ToLower(cfg.Registry) + "/oauth2/exchange",
		tokenClient:   newAuthClient(proxyTransport),
		acrClient:     newAuthClient(newPublicAuthTransport()),
		now:           time.Now,
	}, nil
}

// NewWorkloadIdentityCredentials creates a credential provider for one ACR from
// the values the Azure Workload Identity webhook injects into a pod. An empty
// authorityHost selects the Azure public cloud.
func NewWorkloadIdentityCredentials(registry, clientID, tenantID, tokenPath, authorityHost string) (*FederatedCredentials, error) {
	if !registryauth.IsACR(registry) {
		return nil, errors.New("streaming workload-identity auth: registry must be an ACR login server")
	}

	if clientID == "" || tenantID == "" || tokenPath == "" {
		return nil, errors.New("streaming workload-identity auth: AZURE_CLIENT_ID, AZURE_TENANT_ID and AZURE_FEDERATED_TOKEN_FILE " +
			"must be set; check that the pod has the azure.workload.identity/use label")
	}

	if authorityHost == "" {
		authorityHost = defaultAuthorityHost
	}

	authority, err := url.Parse(authorityHost)
	if err != nil || authority.Scheme != "https" || authority.Host == "" {
		return nil, errors.New("streaming workload-identity auth: AZURE_AUTHORITY_HOST must be an https URL")
	}

	client := newAuthClient(newPublicAuthTransport())

	return &FederatedCredentials{
		registry:      registry,
		clientID:      clientID,
		tenantID:      tenantID,
		tokenPath:     tokenPath,
		tokenEndpoint: authority.JoinPath(tenantID, "oauth2", "v2.0", "token").String(),
		exchangeURL:   "https://" + registry + "/oauth2/exchange",
		tokenClient:   client,
		acrClient:     client,
		now:           time.Now,
	}, nil
}

func newPublicAuthTransport() *http.Transport {
	return &http.Transport{
		Proxy:                 http.ProxyFromEnvironment,
		DialContext:           (&net.Dialer{Timeout: defaultOriginDialTimeout, KeepAlive: 30 * time.Second}).DialContext,
		ForceAttemptHTTP2:     true,
		MaxIdleConns:          16,
		IdleConnTimeout:       defaultOriginIdleConnTimeout,
		TLSHandshakeTimeout:   defaultOriginTLSHandshakeTimeout,
		ResponseHeaderTimeout: originResponseHeaderTimeout,
		TLSClientConfig:       &tls.Config{MinVersion: tls.VersionTLS12},
	}
}

func newAuthClient(transport http.RoundTripper) *http.Client {
	return &http.Client{
		Transport: transport,
		Timeout:   authHTTPTimeout,
		CheckRedirect: func(*http.Request, []*http.Request) error {
			return errors.New("streaming auth: redirects are not allowed")
		},
	}
}

func (c *FederatedCredentials) matches(registry string) bool {
	return strings.EqualFold(strings.TrimSpace(registry), c.registry)
}

func (c *FederatedCredentials) Credentials(ctx context.Context, registry string) (string, string, error) {
	if c == nil || !c.matches(registry) {
		return "", "", nil
	}

	c.mu.Lock()
	if c.refreshToken != "" && c.now().Before(c.expiresAt) {
		tok := c.refreshToken
		c.mu.Unlock()

		return acrRefreshUsername, tok, nil
	}

	if call := c.inflight; call != nil {
		c.mu.Unlock()

		select {
		case <-call.done:
			if call.err != nil {
				return "", "", call.err
			}

			return acrRefreshUsername, call.token, nil
		case <-ctx.Done():
			return "", "", ctx.Err()
		}
	}

	call := &inflightRefresh{done: make(chan struct{})}
	c.inflight = call
	c.mu.Unlock()

	tok, ttl, err := c.mintRefreshToken(ctx)

	c.mu.Lock()
	if err == nil {
		c.refreshToken = tok
		c.expiresAt = c.now().Add(ttl)
	}

	call.token, call.err = tok, err
	c.inflight = nil

	close(call.done)
	c.mu.Unlock()

	if err != nil {
		return "", "", err
	}

	return acrRefreshUsername, tok, nil
}

func (c *FederatedCredentials) Invalidate(registry, failedPassword string) {
	if c == nil || !c.matches(registry) {
		return
	}

	c.mu.Lock()
	if c.refreshToken != "" && (failedPassword == "" || c.refreshToken == failedPassword) {
		c.refreshToken = ""
		c.expiresAt = time.Time{}
	}
	c.mu.Unlock()
}

func (c *FederatedCredentials) mintRefreshToken(ctx context.Context) (string, time.Duration, error) {
	rawToken, err := os.ReadFile(c.tokenPath)
	if err != nil {
		return "", 0, fmt.Errorf("read projected ServiceAccount token: %w", err)
	}

	assertion := strings.TrimSpace(string(rawToken))
	if assertion == "" || len(assertion) > maxTokenResponseLen {
		return "", 0, errors.New("projected ServiceAccount token is empty or oversized")
	}

	aadToken, aadTTL, err := c.exchangeAADToken(ctx, assertion)
	if err != nil {
		return "", 0, err
	}

	refreshToken, err := c.exchangeACRRefreshToken(ctx, aadToken)
	if err != nil {
		return "", 0, err
	}

	ttl := maxRefreshTTL

	if aadTTL > 0 {
		candidate := aadTTL - refreshExpirySkew
		ttl = min(max(candidate, minRefreshTTL), maxRefreshTTL)
	}

	return refreshToken, ttl, nil
}

func (c *FederatedCredentials) exchangeAADToken(ctx context.Context, assertion string) (string, time.Duration, error) {
	form := url.Values{}
	form.Set("grant_type", "client_credentials")
	form.Set("client_assertion_type", "urn:ietf:params:oauth:client-assertion-type:jwt-bearer")
	form.Set("scope", acrTokenScope)
	form.Set("client_assertion", assertion)
	form.Set("client_id", c.clientID)

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.tokenEndpoint, strings.NewReader(form.Encode()))
	if err != nil {
		return "", 0, errors.New("build federated token request failed")
	}

	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")

	resp, err := c.tokenClient.Do(req)
	if err != nil {
		if ctxErr := ctx.Err(); ctxErr != nil {
			return "", 0, ctxErr
		}

		return "", 0, errors.New("federated token exchange failed")
	}
	defer func() { _ = resp.Body.Close() }() //nolint:errcheck // best-effort close

	if resp.StatusCode != http.StatusOK {
		return "", 0, &OriginStatusError{StatusCode: resp.StatusCode}
	}

	var payload struct {
		AccessToken string `json:"access_token"`
		ExpiresIn   int64  `json:"expires_in"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, maxTokenResponseLen)).Decode(&payload); err != nil {
		return "", 0, errors.New("decode federated token response failed")
	}

	if payload.AccessToken == "" {
		return "", 0, errors.New("federated token exchange returned an empty access token")
	}

	var ttl time.Duration
	if payload.ExpiresIn > 0 {
		ttl = time.Duration(payload.ExpiresIn) * time.Second
	}

	return payload.AccessToken, ttl, nil
}

func (c *FederatedCredentials) exchangeACRRefreshToken(ctx context.Context, aadToken string) (string, error) {
	form := url.Values{}
	form.Set("grant_type", "access_token")
	form.Set("service", strings.ToLower(c.registry))
	form.Set("tenant", c.tenantID)
	form.Set("access_token", aadToken)

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.exchangeURL, strings.NewReader(form.Encode()))
	if err != nil {
		return "", errors.New("build ACR token exchange request failed")
	}

	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")

	resp, err := c.acrClient.Do(req)
	if err != nil {
		if ctxErr := ctx.Err(); ctxErr != nil {
			return "", ctxErr
		}

		return "", errors.New("ACR token exchange request failed")
	}
	defer func() { _ = resp.Body.Close() }() //nolint:errcheck // best-effort close

	if resp.StatusCode != http.StatusOK {
		return "", &OriginStatusError{StatusCode: resp.StatusCode}
	}

	var payload struct {
		RefreshToken string `json:"refresh_token"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, maxTokenResponseLen)).Decode(&payload); err != nil {
		return "", errors.New("decode ACR token exchange response failed")
	}

	if payload.RefreshToken == "" {
		return "", errors.New("ACR token exchange returned an empty refresh token")
	}

	return payload.RefreshToken, nil
}

type bearerTokenCache struct {
	now      func() time.Time
	mu       sync.Mutex
	entries  map[string]cachedBearerToken
	inflight map[string]*inflightBearerToken
}

type cachedBearerToken struct {
	value     string
	expiresAt time.Time
}

type inflightBearerToken struct {
	done  chan struct{}
	token string
	err   error
}

func newBearerTokenCache() *bearerTokenCache {
	return &bearerTokenCache{
		now:      time.Now,
		entries:  make(map[string]cachedBearerToken),
		inflight: make(map[string]*inflightBearerToken),
	}
}

func (c *bearerTokenCache) get(key string) string {
	c.mu.Lock()
	defer c.mu.Unlock()

	entry, ok := c.entries[key]
	if !ok {
		return ""
	}

	if !c.now().Before(entry.expiresAt) {
		delete(c.entries, key)

		return ""
	}

	return entry.value
}

func (c *bearerTokenCache) evict(key, failedToken string) {
	c.mu.Lock()
	if entry, ok := c.entries[key]; ok && (failedToken == "" || entry.value == failedToken) {
		delete(c.entries, key)
	}
	c.mu.Unlock()
}

func (c *bearerTokenCache) getOrMint(ctx context.Context, key string, mint func(context.Context) (string, time.Duration, error)) (string, error) {
	c.mu.Lock()
	if entry, ok := c.entries[key]; ok && c.now().Before(entry.expiresAt) {
		c.mu.Unlock()

		return entry.value, nil
	}

	if call, ok := c.inflight[key]; ok {
		c.mu.Unlock()

		select {
		case <-call.done:
			return call.token, call.err
		case <-ctx.Done():
			return "", ctx.Err()
		}
	}

	call := &inflightBearerToken{done: make(chan struct{})}
	c.inflight[key] = call
	c.mu.Unlock()

	tok, ttl, err := mint(ctx)

	c.mu.Lock()
	if err == nil {
		if len(c.entries) >= maxTokenCacheSize {
			now := c.now()
			for k, v := range c.entries {
				if !now.Before(v.expiresAt) {
					delete(c.entries, k)
				}
			}

			if len(c.entries) >= maxTokenCacheSize {
				clear(c.entries)
			}
		}

		c.entries[key] = cachedBearerToken{value: tok, expiresAt: c.now().Add(ttl)}
	}

	call.token, call.err = tok, err

	delete(c.inflight, key)
	close(call.done)
	c.mu.Unlock()

	return tok, err
}

func canonicalScopeKey(registry, rawURL string) string {
	u, err := url.Parse(rawURL)
	if err == nil {
		trimmed := strings.Trim(u.Path, "/")
		if afterV2, ok := strings.CutPrefix(trimmed, "v2/"); ok {
			if idx := strings.LastIndex(afterV2, "/blobs/"); idx > 0 {
				return registry + "|repository:" + afterV2[:idx] + ":pull"
			}
		}
	}

	return registry
}

func parseAuthChallenge(header http.Header) (scheme string, params map[string]string, ok bool) {
	for _, challenge := range dockerauth.ParseAuthHeader(header) {
		switch challenge.Scheme {
		case dockerauth.BearerAuth:
			return "bearer", challenge.Parameters, true
		case dockerauth.BasicAuth:
			return "basic", challenge.Parameters, true
		}
	}

	return "", nil, false
}

func (c *OriginClient) fetchBearerToken(ctx context.Context, registry string, params map[string]string) (string, time.Duration, error) {
	realm := params["realm"]
	if realm == "" {
		return "", 0, errors.New("streaming auth: bearer challenge missing realm")
	}

	realmURL, err := url.Parse(realm)
	if err != nil || !realmURL.IsAbs() || realmURL.Host == "" || realmURL.User != nil || !strings.EqualFold(realmURL.Scheme, "https") {
		return "", 0, errors.New("streaming auth: bearer realm must be an absolute https URL without userinfo")
	}

	q := realmURL.Query()
	if svc := params["service"]; svc != "" {
		q.Set("service", svc)
	}

	if scope := params["scope"]; scope != "" {
		q.Set("scope", scope)
	}

	realmURL.RawQuery = q.Encode()

	for attempt := range 2 {
		var username, password string
		if c.credentials != nil {
			username, password, err = c.credentials.Credentials(ctx, registry)
			if err != nil {
				return "", 0, err
			}
		}

		req, err := http.NewRequestWithContext(ctx, http.MethodGet, realmURL.String(), nil)
		if err != nil {
			return "", 0, errors.New("streaming auth: build bearer token request failed")
		}

		if username != "" || password != "" {
			req.SetBasicAuth(username, password)
		}

		resp, err := c.authClient.Do(req)
		if err != nil {
			if ctxErr := ctx.Err(); ctxErr != nil {
				return "", 0, ctxErr
			}

			return "", 0, errors.New("streaming auth: bearer token request failed")
		}

		if (resp.StatusCode == http.StatusUnauthorized || resp.StatusCode == http.StatusForbidden) && attempt == 0 && c.credentials != nil && password != "" {
			_ = resp.Body.Close() //nolint:errcheck // best-effort close

			c.credentials.Invalidate(registry, password)

			continue
		}

		if resp.StatusCode != http.StatusOK {
			retryAfter := parseRetryAfter(resp.Header.Get("Retry-After"), time.Now())
			_ = resp.Body.Close() //nolint:errcheck // best-effort close

			return "", 0, &OriginStatusError{StatusCode: resp.StatusCode, RetryAfter: retryAfter}
		}

		var body struct {
			Token       string `json:"token"`
			AccessToken string `json:"access_token"`
			ExpiresIn   int    `json:"expires_in"`
		}

		decodeErr := json.NewDecoder(io.LimitReader(resp.Body, maxTokenResponseLen)).Decode(&body)
		_ = resp.Body.Close() //nolint:errcheck // best-effort close

		if decodeErr != nil {
			return "", 0, errors.New("streaming auth: decode bearer token response failed")
		}

		tok := body.Token
		if tok == "" {
			tok = body.AccessToken
		}

		if tok == "" {
			return "", 0, errors.New("streaming auth: token endpoint returned no token")
		}

		ttl := defaultBearerTTL

		if body.ExpiresIn > 0 {
			candidate := time.Duration(body.ExpiresIn)*time.Second - bearerExpirySkew
			ttl = min(max(candidate, minBearerTTL), maxBearerTTL)
		}

		return tok, ttl, nil
	}

	return "", 0, &OriginStatusError{StatusCode: http.StatusUnauthorized}
}
