// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"crypto/tls"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestNodeServingCertificateRequiresAuthenticatedNode(t *testing.T) {
	for _, tc := range []struct {
		name  string
		token string
		tls   bool
	}{
		{name: "no bearer", tls: true},
		{name: "invalid bearer", token: "invalid", tls: true},
		{name: "plain HTTP", token: "valid"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			req := httptest.NewRequest(http.MethodPost, "/cert/node", strings.NewReader("csr"))
			if tc.tls {
				req.TLS = &tls.ConnectionState{}
			}

			if tc.token != "" {
				req.Header.Set("Authorization", "Bearer "+tc.token)
			}

			rec := httptest.NewRecorder()
			nodeServingCertificateHandler(nil, tokenEndpointConfig{
				nodeServiceAccount: "unbounded-system:unbounded-net-node",
				verifier:           fakeServiceAccountTokenVerifier{err: errors.New("invalid token")},
			})(rec, req)

			if rec.Code != http.StatusUnauthorized && (tc.name != "plain HTTP" || rec.Code != http.StatusMethodNotAllowed) {
				t.Fatalf("certificate endpoint returned %d", rec.Code)
			}
		})
	}
}
