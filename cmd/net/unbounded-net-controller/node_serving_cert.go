// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"encoding/json"
	"io"
	"net/http"
	"strings"

	"k8s.io/klog/v2"

	"github.com/Azure/unbounded/cmd/net/internal/certmanager"
)

func nodeServingCertificateHandler(manager *certmanager.CertManager, cfg tokenEndpointConfig) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost || r.TLS == nil {
			http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
			return
		}

		bearer := strings.TrimPrefix(r.Header.Get("Authorization"), "Bearer ")
		if bearer == "" || bearer == r.Header.Get("Authorization") {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}

		identity, err := authenticateNodeTokenRequest(r, cfg, bearer, true)
		if err != nil || identity.NodeName == "" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}

		csr, err := io.ReadAll(http.MaxBytesReader(w, r.Body, 8192))
		if err != nil {
			http.Error(w, "invalid request", http.StatusBadRequest)
			return
		}

		cert, err := manager.SignNodeCSR(r.Context(), identity.NodeName, csr)
		if err != nil {
			http.Error(w, "certificate unavailable", http.StatusServiceUnavailable)
			return
		}

		w.Header().Set("Content-Type", "application/json")

		if err := json.NewEncoder(w).Encode(map[string]string{"certificate": string(cert)}); err != nil {
			klog.V(4).Infof("Node certificate response failed: %v", err)
		}
	}
}
