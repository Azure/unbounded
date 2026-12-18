// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/json"
	"encoding/pem"
	"io"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
)

func TestMountedCAUpdatesExistingHTTPAndWebSocketClients(t *testing.T) {
	old := rotatingTLSServer(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/ws" {
			conn, err := websocket.Accept(w, r, nil)
			if err == nil {
				_ = conn.Close(websocket.StatusNormalClosure, "")
			}

			return
		}

		w.WriteHeader(http.StatusOK)
	}))
	defer old.Close()

	renewed := rotatingTLSServer(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/ws" {
			conn, err := websocket.Accept(w, r, nil)
			if err == nil {
				_ = conn.Close(websocket.StatusNormalClosure, "")
			}

			return
		}

		w.WriteHeader(http.StatusOK)
	}))
	defer renewed.Close()

	unrelated := rotatingTLSServer(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	defer unrelated.Close()

	rogue := rotatingTLSServer(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	defer rogue.Close()

	dir, err := os.MkdirTemp("../../../tmp", "node-ca-client-")
	if err != nil {
		t.Fatal(err)
	}

	t.Cleanup(func() { _ = os.RemoveAll(dir) })

	mount := filepath.Join(dir, "ca.crt")
	cluster := filepath.Join(dir, "cluster.crt")
	oldCA := certPEM(old)
	newCA := certPEM(renewed)

	if err := os.WriteFile(mount, oldCA, 0o600); err != nil {
		t.Fatal(err)
	}

	if err := os.WriteFile(cluster, certPEM(unrelated), 0o600); err != nil {
		t.Fatal(err)
	}

	client := newStatusPushHTTPClientWithCAPaths(5*time.Second, mount, cluster)
	requestOK := func(url string) {
		t.Helper()

		resp, err := client.Get(url)
		if err != nil {
			t.Fatal(err)
		}

		_ = resp.Body.Close()

		if resp.StatusCode != http.StatusOK {
			t.Fatalf("%s returned %s", url, resp.Status)
		}
	}

	requestRejected := func(url string) {
		t.Helper()

		resp, err := client.Get(url)
		if err == nil {
			_ = resp.Body.Close()

			t.Fatalf("unexpectedly trusted %s", url)
		}
	}

	wsOK := func(url string) {
		t.Helper()

		conn, _, err := websocket.Dial(t.Context(), "ws"+strings.TrimPrefix(url, "http")+"/ws",
			&websocket.DialOptions{HTTPClient: client})
		if err != nil {
			t.Fatal(err)
		}

		_ = conn.CloseNow()
	}

	wsRejected := func(url string) {
		t.Helper()

		conn, _, err := websocket.Dial(t.Context(), "ws"+strings.TrimPrefix(url, "http")+"/ws",
			&websocket.DialOptions{HTTPClient: client})
		if err == nil {
			_ = conn.CloseNow()

			t.Fatalf("unexpectedly trusted websocket at %s", url)
		}
	}

	requestOK(old.URL)
	wsOK(old.URL)
	requestRejected(renewed.URL)
	wsRejected(renewed.URL)
	requestRejected(rogue.URL)

	// The operator publishes both roots before switching the serving Secret.
	if err := os.WriteFile(mount, append(oldCA, newCA...), 0o600); err != nil {
		t.Fatal(err)
	}

	requestOK(old.URL)
	requestOK(renewed.URL)
	wsOK(renewed.URL)
	requestOK(unrelated.URL) // The API server's separate CA stays trusted.
	requestRejected(rogue.URL)
	wsRejected(rogue.URL)
	requestRejected(strings.Replace(renewed.URL, "127.0.0.1", "localhost", 1))

	if err := os.WriteFile(mount, newCA, 0o600); err != nil {
		t.Fatal(err)
	}

	requestOK(renewed.URL)
	requestRejected(old.URL)
	wsRejected(old.URL)

	if err := os.WriteFile(mount, []byte("invalid CA"), 0o600); err != nil {
		t.Fatal(err)
	}

	requestRejected(renewed.URL)
}

func TestHMACTokenExchangeReloadsMountedCA(t *testing.T) {
	serveToken := func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/token" || r.Header.Get("Authorization") != "Bearer sa-token" {
			http.Error(w, "invalid token request", http.StatusUnauthorized)
			return
		}

		_ = json.NewEncoder(w).Encode(hmacTokenResponse{
			Token: "issued", NodeName: "node-a", ExpiresAt: time.Now().Add(time.Hour),
		})
	}

	old := rotatingTLSServer(t, http.HandlerFunc(serveToken))
	defer old.Close()

	renewed := rotatingTLSServer(t, http.HandlerFunc(serveToken))
	defer renewed.Close()

	dir, err := os.MkdirTemp("../../../tmp", "node-ca-token-")
	if err != nil {
		t.Fatal(err)
	}

	t.Cleanup(func() { _ = os.RemoveAll(dir) })

	mount := filepath.Join(dir, "ca.crt")
	tokenPath := filepath.Join(dir, "token")

	if err := os.WriteFile(mount, certPEM(old), 0o600); err != nil {
		t.Fatal(err)
	}

	if err := os.WriteFile(tokenPath, []byte("sa-token"), 0o600); err != nil {
		t.Fatal(err)
	}

	client := newTokenExchangeHTTPClient()
	client.Transport = newStatusPushHTTPClientWithCAPaths(5*time.Second, mount,
		filepath.Join(dir, "missing-cluster-ca")).Transport

	manager := &hmacTokenManager{
		nodeName: "node-a", saTokenPath: tokenPath,
		tokenURLs: []string{old.URL + "/token"}, client: client,
	}
	if _, err := manager.getToken(); err != nil {
		t.Fatal(err)
	}

	manager.tokenURLs = []string{renewed.URL + "/token"}
	manager.invalidate()

	if _, err := manager.getToken(); err == nil {
		t.Fatal("token exchange trusted unmounted controller CA")
	}

	if err := os.WriteFile(mount, append(certPEM(old), certPEM(renewed)...), 0o600); err != nil {
		t.Fatal(err)
	}

	token, err := manager.getToken()
	if err != nil || token != "issued" {
		t.Fatalf("token exchange after mounted CA rotation: token %q, err %v", token, err)
	}

	// A redirected token request must not send its bearer token or JSON body.
	redirected := rotatingTLSServer(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/token" {
			http.Redirect(w, r, "/sink", http.StatusTemporaryRedirect)
			return
		}

		t.Error("token request followed redirect")

		_, _ = io.Copy(io.Discard, r.Body)
	}))
	defer redirected.Close()

	if err := os.WriteFile(mount, append(certPEM(renewed), certPEM(redirected)...), 0o600); err != nil {
		t.Fatal(err)
	}

	manager.tokenURLs = []string{redirected.URL + "/token"}
	manager.invalidate()

	if _, err := manager.getToken(); err == nil {
		t.Fatal("redirected token exchange unexpectedly succeeded")
	}
}

func certPEM(server *httptest.Server) []byte {
	return pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: server.Certificate().Raw})
}

func rotatingTLSServer(t *testing.T, handler http.Handler) *httptest.Server {
	t.Helper()

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}

	serial, err := rand.Int(rand.Reader, new(big.Int).Lsh(big.NewInt(1), 128))
	if err != nil {
		t.Fatal(err)
	}

	now := time.Now()
	template := &x509.Certificate{
		SerialNumber: serial, Subject: pkix.Name{CommonName: "test-controller"},
		NotBefore: now.Add(-time.Minute), NotAfter: now.Add(time.Hour),
		IPAddresses:           []net.IP{net.ParseIP("127.0.0.1")},
		KeyUsage:              x509.KeyUsageDigitalSignature | x509.KeyUsageCertSign,
		ExtKeyUsage:           []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		BasicConstraintsValid: true, IsCA: true,
	}

	der, err := x509.CreateCertificate(rand.Reader, template, template, key.Public(), key)
	if err != nil {
		t.Fatal(err)
	}

	privateKey, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		t.Fatal(err)
	}

	cert, err := tls.X509KeyPair(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}),
		pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: privateKey}))
	if err != nil {
		t.Fatal(err)
	}

	server := httptest.NewUnstartedServer(handler)
	server.TLS = &tls.Config{MinVersion: tls.VersionTLS12, Certificates: []tls.Certificate{cert}}
	server.StartTLS()

	return server
}
