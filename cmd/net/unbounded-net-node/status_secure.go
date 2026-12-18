// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"bytes"
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	authenticationv1 "k8s.io/api/authentication/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes"
	"k8s.io/klog/v2"
)

const (
	nodeServingCAPath          = "/var/run/secrets/unbounded-net/ca.crt"
	nodeServingCACheckInterval = 5 * time.Second
)

func statusPath(path string) bool {
	return path == "/status" || strings.HasPrefix(path, "/status/")
}

func localStatusOnly(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if statusPath(r.URL.Path) {
			host, _, err := net.SplitHostPort(r.RemoteAddr)
			if err != nil || !net.ParseIP(host).IsLoopback() {
				http.Error(w, "status requires authenticated TLS", http.StatusForbidden)
				return
			}
		}

		next.ServeHTTP(w, r)
	})
}

func authenticatedStatus(next http.Handler, client kubernetes.Interface, namespace string) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !statusPath(r.URL.Path) {
			next.ServeHTTP(w, r)
			return
		}

		const prefix = "Bearer "

		token := strings.TrimPrefix(r.Header.Get("Authorization"), prefix)
		if token == "" || token == r.Header.Get("Authorization") {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}

		ctx, cancel := context.WithTimeout(r.Context(), 5*time.Second)
		defer cancel()

		review, err := client.AuthenticationV1().TokenReviews().Create(ctx, &authenticationv1.TokenReview{
			Spec: authenticationv1.TokenReviewSpec{Token: token},
		}, metav1.CreateOptions{})
		if err != nil || review.Status.Error != "" || !review.Status.Authenticated ||
			review.Status.User.Username != "system:serviceaccount:"+namespace+":unbounded-net-controller" {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}

		next.ServeHTTP(w, r)
	})
}

func requestNodeServingCert(ctx context.Context, nodeName string) (tls.Certificate, error) {
	host := strings.TrimSpace(os.Getenv("UNBOUNDED_NET_CONTROLLER_SERVICE_HOST"))
	if host == "" {
		return tls.Certificate{}, fmt.Errorf("controller service host unavailable")
	}

	port := strings.TrimSpace(os.Getenv("UNBOUNDED_NET_CONTROLLER_SERVICE_PORT"))
	if port == "" {
		port = "9999"
	}

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return tls.Certificate{}, err
	}

	csrDER, err := x509.CreateCertificateRequest(rand.Reader, &x509.CertificateRequest{
		Subject: pkix.Name{CommonName: "unbounded-net-node:" + nodeName},
	}, key)
	if err != nil {
		return tls.Certificate{}, err
	}

	csr := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE REQUEST", Bytes: csrDER})

	token, err := os.ReadFile(serviceAccountTokenPath)
	if err != nil {
		return tls.Certificate{}, err
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodPost,
		"https://"+net.JoinHostPort(host, port)+"/cert/node", bytes.NewReader(csr))
	if err != nil {
		return tls.Certificate{}, err
	}

	req.Header.Set("Authorization", "Bearer "+strings.TrimSpace(string(token)))

	client := newStatusPushHTTPClient(10 * time.Second)
	client.CheckRedirect = func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }

	resp, err := client.Do(req)
	if err != nil {
		return tls.Certificate{}, err
	}

	defer func() {
		if err := resp.Body.Close(); err != nil {
			klog.V(4).Infof("Node certificate response close failed: %v", err)
		}
	}()

	if resp.StatusCode != http.StatusOK {
		return tls.Certificate{}, fmt.Errorf("node certificate request returned %d", resp.StatusCode)
	}

	var result struct {
		Certificate string `json:"certificate"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, 16*1024)).Decode(&result); err != nil {
		return tls.Certificate{}, err
	}

	block, _ := pem.Decode([]byte(result.Certificate))
	if block == nil || block.Type != "CERTIFICATE" {
		return tls.Certificate{}, fmt.Errorf("invalid node certificate response")
	}

	cert, err := x509.ParseCertificate(block.Bytes)
	if err != nil {
		return tls.Certificate{}, err
	}

	if cert.Subject.CommonName != "unbounded-net-node:"+nodeName || time.Until(cert.NotAfter) <= 0 {
		return tls.Certificate{}, fmt.Errorf("incorrect node certificate identity or expiry")
	}

	caPEM, err := readNodeServingCA()
	if err != nil {
		return tls.Certificate{}, err
	}

	roots := x509.NewCertPool()
	if !roots.AppendCertsFromPEM(caPEM) {
		return tls.Certificate{}, fmt.Errorf("invalid mounted node serving CA")
	}

	if _, err := cert.Verify(x509.VerifyOptions{Roots: roots, KeyUsages: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}}); err != nil {
		return tls.Certificate{}, fmt.Errorf("verify node serving certificate: %w", err)
	}

	publicKey, err := x509.MarshalPKIXPublicKey(key.Public())
	if err != nil {
		return tls.Certificate{}, err
	}

	certKey, err := x509.MarshalPKIXPublicKey(cert.PublicKey)
	if err != nil || !bytes.Equal(publicKey, certKey) {
		return tls.Certificate{}, fmt.Errorf("node serving certificate does not match requested key")
	}

	return tls.Certificate{Certificate: [][]byte{block.Bytes}, PrivateKey: key, Leaf: cert}, nil
}

func readNodeServingCA() ([]byte, error) {
	return os.ReadFile(nodeServingCAPath)
}

func refreshNodeServingCertificate(
	ctx context.Context, nodeName string, current *atomic.Pointer[tls.Certificate],
	readCA func() ([]byte, error), request func(context.Context, string) (tls.Certificate, error),
	checkInterval time.Duration,
) {
	ticker := time.NewTicker(checkInterval)
	defer ticker.Stop()

	var lastCA []byte

	nextRenewal := time.Time{}

	for {
		caPEM, err := readCA()
		if err == nil && len(caPEM) != 0 {
			if current.Load() == nil || !bytes.Equal(lastCA, caPEM) || !time.Now().Before(nextRenewal) {
				cert, requestErr := request(ctx, nodeName)
				if requestErr != nil {
					klog.Warningf("Node serving certificate unavailable: %v", requestErr)
				} else {
					current.Store(&cert)

					lastCA = append(lastCA[:0], caPEM...)
					nextRenewal = time.Now().Add(time.Hour)
				}
			}
		} else {
			klog.V(2).Infof("Node serving CA unavailable: %v", err)
		}

		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
		}
	}
}

func startSecureStatusServer(ctx context.Context, healthPort int, state *nodeHealthState, client kubernetes.Interface, namespace string) {
	if healthPort <= 0 {
		return
	}

	var current atomic.Pointer[tls.Certificate]

	server := &http.Server{
		Addr:              ":" + strconv.Itoa(healthPort+1000),
		Handler:           authenticatedStatus(newHealthMux(state), client, namespace),
		ReadHeaderTimeout: 10 * time.Second,
		TLSConfig: &tls.Config{
			MinVersion: tls.VersionTLS12,
			GetCertificate: func(*tls.ClientHelloInfo) (*tls.Certificate, error) {
				cert := current.Load()
				if cert == nil {
					return nil, fmt.Errorf("node serving certificate unavailable")
				}

				return cert, nil
			},
		},
	}

	go func() {
		<-ctx.Done()

		shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()

		if err := server.Shutdown(shutdownCtx); err != nil {
			klog.Errorf("Secure node status shutdown failed: %v", err)
		}
	}()
	go func() {
		refreshNodeServingCertificate(ctx, state.nodeName, &current, readNodeServingCA, requestNodeServingCert, nodeServingCACheckInterval)
	}()

	listener, err := tls.Listen("tcp", server.Addr, server.TLSConfig)
	if err != nil {
		klog.Errorf("Secure node status listener unavailable: %v", err)
		return
	}

	if err := server.Serve(listener); err != nil && err != http.ErrServerClosed {
		klog.Errorf("Secure node status server failed: %v", err)
	}
}
