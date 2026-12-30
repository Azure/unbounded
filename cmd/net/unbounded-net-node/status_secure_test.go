// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"net/http"
	"net/http/httptest"
	"testing"

	authenticationv1 "k8s.io/api/authentication/v1"
	"k8s.io/apimachinery/pkg/runtime"
	k8sfake "k8s.io/client-go/kubernetes/fake"
	ktesting "k8s.io/client-go/testing"
)

func TestStatusListenersAccess(t *testing.T) {
	state := &nodeHealthState{}
	state.setBootstrapSnapshot("node-a", "", "", nil, false)

	client := k8sfake.NewClientset()
	client.PrependReactor("create", "tokenreviews", func(action ktesting.Action) (bool, runtime.Object, error) {
		review := action.(ktesting.CreateAction).GetObject().(*authenticationv1.TokenReview)

		subject := "system:serviceaccount:unbounded-system:unbounded-net-controller"
		if review.Spec.Token != "valid" {
			subject = "system:serviceaccount:unbounded-system:other"
		}

		return true, &authenticationv1.TokenReview{Status: authenticationv1.TokenReviewStatus{
			Authenticated: true, User: authenticationv1.UserInfo{Username: subject},
		}}, nil
	})

	local := httptest.NewServer(localStatusOnly(newHealthMux(state)))
	defer local.Close()

	remote := httptest.NewTLSServer(authenticatedStatus(newHealthMux(state), client, "unbounded-system"))
	defer remote.Close()

	for _, path := range []string{"/status", "/status/json", "/status/summary"} {
		resp, err := http.Get(local.URL + path)
		if err != nil {
			t.Fatal(err)
		}

		_ = resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("local %s: %d", path, resp.StatusCode)
		}

		for _, token := range []string{"", "invalid", "valid"} {
			req, err := http.NewRequest(http.MethodGet, remote.URL+path, nil)
			if err != nil {
				t.Fatal(err)
			}

			if token != "" {
				req.Header.Set("Authorization", "Bearer "+token)
			}

			resp, err := remote.Client().Do(req)
			if err != nil {
				t.Fatal(err)
			}

			_ = resp.Body.Close()

			want := http.StatusUnauthorized
			if token == "valid" {
				want = http.StatusOK
			}

			if resp.StatusCode != want {
				t.Fatalf("remote %s token=%q: got %d, want %d", path, token, resp.StatusCode, want)
			}
		}
	}

	for _, path := range []string{"/healthz", "/readyz", "/metrics"} {
		resp, err := http.Get(local.URL + path)
		if err != nil {
			t.Fatal(err)
		}

		_ = resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("unauthenticated probe/scrape %s: %d", path, resp.StatusCode)
		}
	}

	for _, path := range []string{"/status", "/status/json", "/status/summary", "/status/other"} {
		req := httptest.NewRequest(http.MethodGet, path, nil)
		req.RemoteAddr = "192.0.2.10:1234"
		rec := httptest.NewRecorder()
		localStatusOnly(newHealthMux(state)).ServeHTTP(rec, req)

		if rec.Code != http.StatusForbidden {
			t.Fatalf("plaintext remote %s: %d", path, rec.Code)
		}
	}

	for _, path := range []string{"/healthz", "/metrics"} {
		req := httptest.NewRequest(http.MethodGet, path, nil)
		req.RemoteAddr = "192.0.2.10:1234"
		rec := httptest.NewRecorder()
		localStatusOnly(newHealthMux(state)).ServeHTTP(rec, req)

		if rec.Code != http.StatusOK {
			t.Fatalf("remote probe/scrape %s: %d", path, rec.Code)
		}
	}
}
