// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"net/http"
	"net/http/httptest"
	"os"
	"testing"

	"github.com/Azure/unbounded/cmd/gantry/internal/config"
	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	streamingapi "github.com/Azure/unbounded/cmd/gantry/internal/streaming"
)

func TestRouteNodeLocalHandlersPreservesRawStreamingTarget(t *testing.T) {
	t.Parallel()

	rawTarget := "/blobs/https://data.example/account//docker/registry/v2/blobs/sha256/ab/value/data?sig=a%2Bb%2Fc%3D"
	streamingCalled := false
	streamingHandler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		streamingCalled = true

		if r.RequestURI != rawTarget {
			t.Fatalf("RequestURI = %q, want %q", r.RequestURI, rawTarget)
		}

		w.WriteHeader(http.StatusNoContent)
	})
	mirrorHandler := http.HandlerFunc(func(http.ResponseWriter, *http.Request) {
		t.Fatal("mirror handler called for streaming request")
	})

	req := httptest.NewRequest(http.MethodGet, rawTarget, nil)
	response := httptest.NewRecorder()
	routeNodeLocalHandlers(streamingHandler, mirrorHandler).ServeHTTP(response, req)

	if !streamingCalled || response.Code != http.StatusNoContent {
		t.Fatalf("called/status = %v/%d, want true/204", streamingCalled, response.Code)
	}
}

func TestRouteNodeLocalHandlersFallsBackToMirror(t *testing.T) {
	t.Parallel()

	mirrorCalled := false
	handler := routeNodeLocalHandlers(
		http.HandlerFunc(func(http.ResponseWriter, *http.Request) { t.Fatal("streaming handler called") }),
		http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			mirrorCalled = true

			w.WriteHeader(http.StatusOK)
		}),
	)

	response := httptest.NewRecorder()
	handler.ServeHTTP(response, httptest.NewRequest(http.MethodGet, "/v2/", nil))

	if !mirrorCalled || response.Code != http.StatusOK {
		t.Fatalf("called/status = %v/%d, want true/200", mirrorCalled, response.Code)
	}
}

func TestCanonicalOriginResolverPreservesConfiguredEndpoint(t *testing.T) {
	t.Parallel()

	resolver := newCanonicalOriginResolver([]config.UpstreamRegistry{{
		Name:     "app.azurecr.io",
		Endpoint: "http://127.0.0.1:8578/proxy?ns=app.azurecr.io",
	}})
	d := digest.MustParse("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")

	resolved, ok := resolver(streamingapi.OriginURL{
		Raw:       "https://app.azurecr.io/v2/team/app/blobs/" + d.String(),
		Digest:    d,
		Canonical: true,
	})
	if !ok {
		t.Fatal("canonical origin was not resolved")
	}

	want := "http://127.0.0.1:8578/proxy/v2/team/app/blobs/" + d.String() + "?ns=app.azurecr.io"
	if resolved.Raw != want || resolved.Digest != d || resolved.Canonical || resolved.CanonicalRegistry != "app.azurecr.io" {
		t.Fatalf("resolved origin = %+v, want raw %q and canonical registry app.azurecr.io", resolved, want)
	}
}

func TestCanonicalOriginResolverRejectsUnknownRegistry(t *testing.T) {
	t.Parallel()

	resolver := newCanonicalOriginResolver([]config.UpstreamRegistry{{
		Name:     "app.azurecr.io",
		Endpoint: "http://127.0.0.1:8578?ns=app.azurecr.io",
	}})
	d := digest.MustParse("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")

	if _, ok := resolver(streamingapi.OriginURL{
		Raw:       "https://other.azurecr.io/v2/team/app/blobs/" + d.String(),
		Digest:    d,
		Canonical: true,
	}); ok {
		t.Fatal("unknown registry resolved")
	}
}

func TestNewStreamingCredentials(t *testing.T) {
	t.Parallel()

	t.Run("static credentials_path", func(t *testing.T) {
		t.Parallel()

		dir := t.TempDir()

		credFile := dir + "/creds"
		if err := os.WriteFile(credFile, []byte("user:secret\n"), 0o600); err != nil {
			t.Fatal(err)
		}

		creds, err := newStreamingCredentials(&config.Config{
			UpstreamRegistries: []config.UpstreamRegistry{{Name: "app.azurecr.io", CredentialsPath: credFile}},
		})
		if err != nil {
			t.Fatal(err)
		}

		u, p, err := creds.Credentials(t.Context(), "APP.AZURECR.IO")
		if err != nil || u != "user" || p != "secret" {
			t.Fatalf("creds = (%q, %q, %v)", u, p, err)
		}
	})

	t.Run("external node-auth returns nil provider", func(t *testing.T) {
		t.Parallel()

		dir := t.TempDir()

		authFile := dir + "/node-auth.yaml"
		if err := os.WriteFile(authFile, []byte("mode: external\n"), 0o600); err != nil {
			t.Fatal(err)
		}

		creds, err := newStreamingCredentials(&config.Config{NodeAuthPath: authFile})
		if err != nil || creds != nil {
			t.Fatalf("creds=%v err=%v, want nil/nil", creds, err)
		}
	})

	t.Run("identity-binding without token path fails", func(t *testing.T) {
		t.Parallel()

		dir := t.TempDir()
		authFile := dir + "/node-auth.yaml"
		// Invalid/minimal identity-binding without token path fails validation.
		if err := os.WriteFile(authFile, []byte("mode: aks-identity-binding\nregistry: app.azurecr.io\n"), 0o600); err != nil {
			t.Fatal(err)
		}

		if _, err := newStreamingCredentials(&config.Config{NodeAuthPath: authFile}); err == nil {
			t.Fatal("expected error for incomplete identity-binding policy")
		}
	})
}

func TestNewStreamingCredentialsAzureWorkloadIdentity(t *testing.T) {
	c := &config.Config{UpstreamRegistries: []config.UpstreamRegistry{
		{Name: "app.azurecr.io", AzureWorkloadIdentity: true},
	}}

	t.Setenv("AZURE_CLIENT_ID", "")

	if _, err := newStreamingCredentials(c); err == nil {
		t.Fatal("expected error without the injected environment")
	}

	t.Setenv("AZURE_CLIENT_ID", "11111111-1111-1111-1111-111111111111")
	t.Setenv("AZURE_TENANT_ID", "22222222-2222-2222-2222-222222222222")
	t.Setenv("AZURE_FEDERATED_TOKEN_FILE", "/nonexistent/token")
	t.Setenv("AZURE_AUTHORITY_HOST", "")

	creds, err := newStreamingCredentials(c)
	if err != nil {
		t.Fatal(err)
	}

	// The missing token file proves the registry reached the federated provider.
	if _, _, err := creds.Credentials(t.Context(), "app.azurecr.io"); err == nil {
		t.Fatal("expected token file error")
	}
}
