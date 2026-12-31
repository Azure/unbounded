// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package streaming

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"io"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/httprange"
	"github.com/Azure/unbounded/internal/registryauth"
)

const authTestDigestHex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

func testSelfSignedCAPEM(t *testing.T) string {
	t.Helper()

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}

	tmpl := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{CommonName: "test-ca"},
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().Add(time.Hour),
		IsCA:                  true,
		BasicConstraintsValid: true,
		KeyUsage:              x509.KeyUsageCertSign,
	}

	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &key.PublicKey, key)
	if err != nil {
		t.Fatal(err)
	}

	return string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}))
}

func rewriteTransportToServer(base *http.Transport, target *httptest.Server) *http.Transport {
	targetURL, err := url.Parse(target.URL)
	if err != nil {
		panic(err)
	}

	cloned := base.Clone()
	cloned.Proxy = nil
	cloned.DialContext = func(ctx context.Context, network, _ string) (net.Conn, error) {
		var dialer net.Dialer

		return dialer.DialContext(ctx, network, targetURL.Host)
	}

	return cloned
}

func TestIdentityBindingColdOriginRangeAuthAndRedirectStripping(t *testing.T) {
	t.Parallel()

	payload := []byte("0123456789abcdef")

	var proxyCalls, exchangeCalls, bearerCalls, redirectHits, blobHits atomic.Int64

	var sawAuthOnRedirect atomic.Bool

	// 1. Mock signed blob data endpoint (redirect target).
	dataServer := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		redirectHits.Add(1)

		if r.Header.Get("Authorization") != "" || r.Header.Get("Cookie") != "" || r.Header.Get("Proxy-Authorization") != "" {
			sawAuthOnRedirect.Store(true)
			http.Error(w, "credentials leaked across redirect", http.StatusInternalServerError)

			return
		}

		if r.Header.Get("Range") != "bytes=2-5" {
			http.Error(w, "unexpected range", http.StatusBadRequest)

			return
		}

		w.Header().Set("Content-Range", "bytes 2-5/16")
		w.Header().Set("Content-Length", "4")
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write(payload[2:6]) //nolint:errcheck // test handler
	}))
	t.Cleanup(dataServer.Close)

	dataHost := strings.TrimPrefix(dataServer.URL, "https://")

	// 2. Mock AKS identity-binding token proxy.
	proxyServer := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		proxyCalls.Add(1)

		if err := r.ParseForm(); err != nil {
			http.Error(w, "bad form", http.StatusBadRequest)

			return
		}

		if r.Form.Get("grant_type") != "client_credentials" ||
			r.Form.Get("client_assertion_type") != "urn:ietf:params:oauth:client-assertion-type:jwt-bearer" ||
			r.Form.Get("scope") != acrTokenScope ||
			r.Form.Get("client_assertion") != "sa-jwt-1" ||
			r.Form.Get("client_id") != "11111111-1111-1111-1111-111111111111" {
			http.Error(w, "unexpected proxy form", http.StatusUnauthorized)

			return
		}

		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `{"access_token":"aad-tok-1","expires_in":3600}`) //nolint:errcheck // test handler
	}))
	t.Cleanup(proxyServer.Close)

	// 3. Mock private ACR serving /oauth2/exchange, /oauth2/token, and /v2/.../blobs/... -> 307 dataServer.
	acrServer := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/oauth2/exchange":
			exchangeCalls.Add(1)

			if err := r.ParseForm(); err != nil {
				http.Error(w, "bad form", http.StatusBadRequest)

				return
			}

			if r.Form.Get("grant_type") != "access_token" ||
				r.Form.Get("service") != "private.azurecr.io" ||
				r.Form.Get("tenant") != "22222222-2222-2222-2222-222222222222" ||
				r.Form.Get("access_token") != "aad-tok-1" {
				http.Error(w, "bad exchange", http.StatusUnauthorized)

				return
			}

			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, `{"refresh_token":"acr-refresh-1"}`)
		case "/oauth2/token":
			bearerCalls.Add(1)

			user, pass, ok := r.BasicAuth()
			if !ok || user != acrRefreshUsername || pass != "acr-refresh-1" {
				http.Error(w, "bad refresh token", http.StatusUnauthorized)

				return
			}

			if r.URL.Query().Get("scope") != "repository:team/app:pull" {
				http.Error(w, "unexpected scope", http.StatusBadRequest)

				return
			}

			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, `{"access_token":"acr-bearer-1","expires_in":300}`)
		default:
			blobHits.Add(1)

			if r.Header.Get("Authorization") != "Bearer acr-bearer-1" {
				w.Header().Set("WWW-Authenticate", `Bearer realm="https://private.azurecr.io/oauth2/token",service="private.azurecr.io",scope="repository:team/app:pull"`)
				w.WriteHeader(http.StatusUnauthorized)

				return
			}

			redirectURL := "https://data.blob.core.windows.net/docker/registry/v2/blobs/sha256/" + authTestDigestHex[:2] + "/" + authTestDigestHex + "/data?sig=signed"
			http.Redirect(w, r, redirectURL, http.StatusTemporaryRedirect)
		}
	}))
	t.Cleanup(acrServer.Close)

	tokenFile := filepath.Join(t.TempDir(), "token")
	if err := os.WriteFile(tokenFile, []byte("sa-jwt-1\n"), 0o600); err != nil {
		t.Fatal(err)
	}

	proxyCA := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: proxyServer.Certificate().Raw})

	proxyURL, err := url.Parse(proxyServer.URL)
	if err != nil {
		t.Fatal(err)
	}

	proxyIP, _, err := net.SplitHostPort(proxyURL.Host)
	if err != nil {
		t.Fatal(err)
	}

	cfg := registryauth.Config{
		Mode:         registryauth.IdentityBindingMode,
		Registry:     "private.azurecr.io",
		ClientID:     "11111111-1111-1111-1111-111111111111",
		TenantID:     "22222222-2222-2222-2222-222222222222",
		SNIName:      "example.com",
		ProxyAddress: proxyIP,
		Audience:     "api://AKSIdentityBinding",
		CACert:       string(proxyCA),
	}

	creds, err := NewIdentityBindingCredentials(cfg, tokenFile)
	if err != nil {
		t.Fatal(err)
	}

	// Route test proxy & ACR endpoints to our TLS test servers.
	creds.tokenEndpoint = proxyServer.URL
	creds.tokenClient = proxyServer.Client()
	creds.exchangeURL = acrServer.URL + "/oauth2/exchange"
	creds.acrClient = acrServer.Client()

	policy := URLPolicy{AllowedHostSuffixes: []string{".azurecr.io", ".blob.core.windows.net"}}
	client := NewOriginClient(policy, WithOriginCredentials(creds))

	// Route private.azurecr.io -> acrServer and data.blob.core.windows.net -> dataServer.
	combinedPool := x509.NewCertPool()
	combinedPool.AddCert(acrServer.Certificate())
	combinedPool.AddCert(dataServer.Certificate())

	acrHost := strings.TrimPrefix(acrServer.URL, "https://")
	transport := acrServer.Client().Transport.(*http.Transport).Clone()
	transport.Proxy = nil
	transport.TLSClientConfig = transport.TLSClientConfig.Clone()
	transport.TLSClientConfig.RootCAs = combinedPool
	transport.TLSClientConfig.InsecureSkipVerify = true // test server cert is for 127.0.0.1/example.com
	transport.DialContext = func(ctx context.Context, network, addr string) (net.Conn, error) {
		var dialer net.Dialer

		host, _, splitErr := net.SplitHostPort(addr)
		if splitErr != nil {
			return nil, splitErr
		}

		if host == "data.blob.core.windows.net" {
			return dialer.DialContext(ctx, network, dataHost)
		}

		return dialer.DialContext(ctx, network, acrHost)
	}
	client.hc.Transport = transport
	client.authClient.Transport = transport

	d := digest.MustParse("sha256:" + authTestDigestHex)
	origin := OriginURL{
		Raw:               "https://private.azurecr.io/v2/team/app/blobs/" + d.String(),
		Digest:            d,
		CanonicalRegistry: "private.azurecr.io",
	}

	// Run 12 concurrent cold range reads: verify singleflight deduplication and exact data.
	var wg sync.WaitGroup

	errs := make(chan error, 12)

	for range 12 {
		wg.Add(1)

		go func() {
			defer wg.Done()

			rc, total, _, fetchErr := client.FetchRange(context.Background(), origin, httprange.Range{Start: 2, End: 5})
			if fetchErr != nil {
				errs <- fetchErr

				return
			}

			got, readErr := io.ReadAll(rc)
			_ = rc.Close()

			if readErr != nil {
				errs <- readErr

				return
			}

			if total != 16 || string(got) != "2345" {
				errs <- io.ErrUnexpectedEOF
			}
		}()
	}

	wg.Wait()
	close(errs)

	for err := range errs {
		t.Fatalf("concurrent cold fetch failed: %v", err)
	}

	if sawAuthOnRedirect.Load() {
		t.Fatal("credentials leaked across redirect hop")
	}

	if proxyCalls.Load() != 1 || exchangeCalls.Load() != 1 || bearerCalls.Load() != 1 {
		t.Fatalf("token exchanges = proxy:%d exchange:%d bearer:%d, want 1/1/1", proxyCalls.Load(), exchangeCalls.Load(), bearerCalls.Load())
	}

	if redirectHits.Load() != 12 {
		t.Fatalf("redirect hits = %d, want 12", redirectHits.Load())
	}

	// Subsequent read reuses the cached Bearer token without another challenge.
	beforeBlobs := blobHits.Load()

	rc, total, _, err := client.FetchRange(context.Background(), origin, httprange.Range{Start: 2, End: 5})
	if err != nil {
		t.Fatalf("warm token fetch: %v", err)
	}

	got, err := io.ReadAll(rc)
	_ = rc.Close()

	if err != nil || total != 16 || string(got) != "2345" {
		t.Fatalf("warm fetch = %q total=%d err=%v", got, total, err)
	}

	if blobHits.Load() != beforeBlobs+1 || bearerCalls.Load() != 1 {
		t.Fatalf("warm read did not reuse cached bearer token: blobHits=%d bearerCalls=%d", blobHits.Load()-beforeBlobs, bearerCalls.Load())
	}
}

func TestIdentityBindingInvalidatesStaleRefreshTokenAndRetriesOnce(t *testing.T) {
	t.Parallel()

	var refreshAttempt atomic.Int64

	var bearerAttempts atomic.Int64

	tokenServer := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/oauth2/token":
			n := bearerAttempts.Add(1)

			_, pass, ok := r.BasicAuth()
			if !ok {
				http.Error(w, "missing auth", http.StatusUnauthorized)

				return
			}

			if n == 1 && pass == "stale-refresh" {
				http.Error(w, "revoked", http.StatusUnauthorized)

				return
			}

			if pass != "fresh-refresh" {
				http.Error(w, "wrong refresh", http.StatusUnauthorized)

				return
			}

			_, _ = io.WriteString(w, `{"token":"fresh-bearer","expires_in":300}`) //nolint:errcheck // test handler
		default:
			if r.Header.Get("Authorization") != "Bearer fresh-bearer" {
				w.Header().Set("WWW-Authenticate", `Bearer realm="https://private.azurecr.io/oauth2/token",service="private.azurecr.io",scope="repository:team/app:pull"`)
				w.WriteHeader(http.StatusUnauthorized)

				return
			}

			w.Header().Set("Content-Range", "bytes 0-3/4")
			w.Header().Set("Content-Length", "4")
			w.WriteHeader(http.StatusPartialContent)
			_, _ = io.WriteString(w, "abcd") //nolint:errcheck // test handler
		}
	}))
	t.Cleanup(tokenServer.Close)

	stub := &testCredentialProvider{
		creds: func(_ context.Context, registry string) (string, string, error) {
			if registry != "private.azurecr.io" {
				return "", "", nil
			}

			if refreshAttempt.Load() == 0 {
				return acrRefreshUsername, "stale-refresh", nil
			}

			return acrRefreshUsername, "fresh-refresh", nil
		},
		invalidate: func(_, failed string) {
			if failed == "stale-refresh" {
				refreshAttempt.Add(1)
			}
		},
	}

	client := NewOriginClient(URLPolicy{AllowedHostSuffixes: []string{".azurecr.io"}}, WithOriginCredentials(stub))
	tr := rewriteTransportToServer(tokenServer.Client().Transport.(*http.Transport), tokenServer)
	tr.TLSClientConfig = tr.TLSClientConfig.Clone()
	tr.TLSClientConfig.InsecureSkipVerify = true
	client.hc.Transport = tr
	client.authClient.Transport = tr

	d := digest.MustParse("sha256:" + authTestDigestHex)
	origin := OriginURL{
		Raw:               "https://private.azurecr.io/v2/team/app/blobs/" + d.String(),
		Digest:            d,
		CanonicalRegistry: "private.azurecr.io",
	}

	rc, total, _, err := client.FetchRange(context.Background(), origin, httprange.Range{Start: 0, End: 3})
	if err != nil {
		t.Fatalf("FetchRange after refresh invalidation: %v", err)
	}

	got, err := io.ReadAll(rc)
	_ = rc.Close()

	if err != nil || total != 4 || string(got) != "abcd" {
		t.Fatalf("got=%q total=%d err=%v", got, total, err)
	}

	if refreshAttempt.Load() != 1 || bearerAttempts.Load() != 2 {
		t.Fatalf("refresh invalidations=%d bearerAttempts=%d, want 1/2", refreshAttempt.Load(), bearerAttempts.Load())
	}
}

func TestOriginClientNeverSendsCredentialsToSignedOrPlaintextEndpoints(t *testing.T) {
	t.Parallel()

	var authHeaderSeen atomic.Bool

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "" {
			authHeaderSeen.Store(true)
		}

		w.Header().Set("WWW-Authenticate", `Basic realm="private"`)
		w.WriteHeader(http.StatusUnauthorized)
	}))
	t.Cleanup(server.Close)

	creds := NewCompositeCredentialProvider(map[string]StaticCredential{
		"localhost": {Username: "u", Password: "p"},
	}, nil)
	client := NewOriginClient(URLPolicy{AllowedHostSuffixes: []string{"localhost"}, AllowHTTP: true}, WithOriginCredentials(creds))
	d := digest.MustParse("sha256:" + authTestDigestHex)

	// 1. Plaintext canonical HTTP endpoint must not send credentials.
	raw := strings.Replace(server.URL, "127.0.0.1", "localhost", 1) + "/v2/team/app/blobs/" + d.String()

	_, _, _, err := client.FetchRange(context.Background(), OriginURL{
		Raw:               raw,
		Digest:            d,
		CanonicalRegistry: "localhost",
	}, httprange.Range{Start: 0, End: 3})
	if err == nil {
		t.Fatal("expected 401 on plaintext canonical endpoint")
	}

	// 2. Non-canonical signed URL must not send credentials.
	_, _, _, err = client.FetchRange(context.Background(), OriginURL{
		Raw:    raw + "?sig=abc",
		Digest: d,
	}, httprange.Range{Start: 0, End: 3})
	if err == nil {
		t.Fatal("expected 401 on signed URL")
	}

	if authHeaderSeen.Load() {
		t.Fatal("Authorization header was sent to plaintext or signed endpoint")
	}
}

func TestOriginClientRejectsNonHTTPSBearerRealm(t *testing.T) {
	t.Parallel()

	server := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("WWW-Authenticate", `Bearer realm="http://evil.example/token",service="private.azurecr.io",scope="repository:team/app:pull"`)
		w.WriteHeader(http.StatusUnauthorized)
	}))
	t.Cleanup(server.Close)

	creds := NewCompositeCredentialProvider(map[string]StaticCredential{
		"private.azurecr.io": {Username: "u", Password: "p"},
	}, nil)
	client := NewOriginClient(URLPolicy{AllowedHostSuffixes: []string{".azurecr.io"}}, WithOriginCredentials(creds))
	tr := rewriteTransportToServer(server.Client().Transport.(*http.Transport), server)
	tr.TLSClientConfig = tr.TLSClientConfig.Clone()
	tr.TLSClientConfig.InsecureSkipVerify = true
	client.hc.Transport = tr
	client.authClient.Transport = tr

	d := digest.MustParse("sha256:" + authTestDigestHex)

	_, _, _, err := client.FetchRange(context.Background(), OriginURL{
		Raw:               "https://private.azurecr.io/v2/team/app/blobs/" + d.String(),
		Digest:            d,
		CanonicalRegistry: "private.azurecr.io",
	}, httprange.Range{Start: 0, End: 3})
	if err == nil || !strings.Contains(err.Error(), "https URL") {
		t.Fatalf("error = %v, want non-HTTPS realm rejection", err)
	}
}

func TestIdentityBindingCredentialsIgnoresOtherRegistries(t *testing.T) {
	t.Parallel()

	cfg := registryauth.Config{
		Mode:         registryauth.IdentityBindingMode,
		Registry:     "owned.azurecr.io",
		ClientID:     "11111111-1111-1111-1111-111111111111",
		TenantID:     "22222222-2222-2222-2222-222222222222",
		SNIName:      "proxy.example.com",
		ProxyAddress: "10.0.0.1",
		Audience:     "api://AKSIdentityBinding",
		CACert:       testSelfSignedCAPEM(t),
	}

	creds, err := NewIdentityBindingCredentials(cfg, "/nonexistent/token")
	if err != nil {
		t.Fatal(err)
	}

	user, pass, err := creds.Credentials(context.Background(), "other.azurecr.io")
	if err != nil || user != "" || pass != "" {
		t.Fatalf("other registry got (%q, %q, %v), want empty/nil", user, pass, err)
	}
}

func TestWorkloadIdentityCredentialsExchange(t *testing.T) {
	t.Parallel()

	const (
		clientID = "11111111-1111-1111-1111-111111111111"
		tenantID = "22222222-2222-2222-2222-222222222222"
	)

	aadServer := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/"+tenantID+"/oauth2/v2.0/token" ||
			r.PostFormValue("client_id") != clientID ||
			r.PostFormValue("client_assertion") != "sa-jwt" ||
			r.PostFormValue("scope") != acrTokenScope {
			w.WriteHeader(http.StatusBadRequest)

			return
		}

		_, _ = io.WriteString(w, `{"access_token":"aad-token","expires_in":3600}`)
	}))
	t.Cleanup(aadServer.Close)

	acrServer := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.PostFormValue("access_token") != "aad-token" || r.PostFormValue("service") != "private.azurecr.io" {
			w.WriteHeader(http.StatusBadRequest)

			return
		}

		_, _ = io.WriteString(w, `{"refresh_token":"acr-refresh"}`)
	}))
	t.Cleanup(acrServer.Close)

	tokenFile := filepath.Join(t.TempDir(), "token")
	if err := os.WriteFile(tokenFile, []byte("sa-jwt\n"), 0o600); err != nil {
		t.Fatal(err)
	}

	creds, err := NewWorkloadIdentityCredentials("private.azurecr.io", clientID, tenantID, tokenFile, aadServer.URL+"/")
	if err != nil {
		t.Fatal(err)
	}

	creds.tokenClient = aadServer.Client()
	creds.acrClient = acrServer.Client()
	creds.exchangeURL = acrServer.URL + "/oauth2/exchange"

	// A nil and a non-matching fallback must not hide the provider behind them.
	other := &testCredentialProvider{creds: func(context.Context, string) (string, string, error) { return "", "", nil }}

	user, pass, err := NewCompositeCredentialProvider(nil, nil, other, creds).Credentials(context.Background(), "private.azurecr.io")
	if err != nil || user != acrRefreshUsername || pass != "acr-refresh" {
		t.Fatalf("Credentials = (%q, %q, %v)", user, pass, err)
	}
}

type testCredentialProvider struct {
	creds      func(context.Context, string) (string, string, error)
	invalidate func(string, string)
}

func (p *testCredentialProvider) Credentials(ctx context.Context, registry string) (string, string, error) {
	return p.creds(ctx, registry)
}

func (p *testCredentialProvider) Invalidate(registry, failedPassword string) {
	if p.invalidate != nil {
		p.invalidate(registry, failedPassword)
	}
}
