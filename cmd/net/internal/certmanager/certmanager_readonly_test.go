// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package certmanager

import (
	"bytes"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"net"
	"testing"
	"time"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes/fake"
)

func TestReadOnlyServingCertificateReloadAndNodeSigning(t *testing.T) {
	client := fake.NewClientset(&corev1.Node{
		ObjectMeta: metav1.ObjectMeta{Name: "edge"},
		Status: corev1.NodeStatus{Addresses: []corev1.NodeAddress{{
			Type: corev1.NodeInternalIP, Address: "10.2.3.4",
		}}},
	})
	opts := Options{Clientset: client, Namespace: "unbounded-system", ServiceName: "unbounded-net-controller"}
	// Seed an existing Secret exactly as a prior controller installation did.
	legacy := NewCertManager(opts)
	if err := legacy.EnsureCertificate(t.Context()); err != nil {
		t.Fatal(err)
	}

	opts.ReadOnly = true
	reader := NewCertManager(opts)

	client.ClearActions()

	if err := reader.EnsureCertificate(t.Context()); err != nil {
		t.Fatal(err)
	}

	if got := reader.HMACKey(); !bytes.Equal(got, legacy.HMACKey()) {
		t.Fatal("operator-owned reload did not preserve issued token key")
	}

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}

	csrDER, err := x509.CreateCertificateRequest(rand.Reader,
		&x509.CertificateRequest{Subject: pkix.Name{CommonName: "edge"}, DNSNames: []string{"not-a-node"}},
		key)
	if err != nil {
		t.Fatal(err)
	}

	csr := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE REQUEST", Bytes: csrDER})

	signed, err := reader.SignNodeCSR(t.Context(), "edge", csr)
	if err != nil {
		t.Fatal(err)
	}

	leaf, err := x509.ParseCertificate(pemBlockForReadOnlyTest(t, signed))
	if err != nil {
		t.Fatal(err)
	}

	roots := x509.NewCertPool()
	roots.AppendCertsFromPEM(reader.CABundle())

	if _, err := leaf.Verify(x509.VerifyOptions{
		Roots: roots, DNSName: "10.2.3.4", KeyUsages: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	}); err != nil || len(leaf.DNSNames) != 0 || len(leaf.IPAddresses) != 1 ||
		!leaf.IPAddresses[0].Equal(net.ParseIP("10.2.3.4")) {
		t.Fatalf("node serving certificate did not verify for Node internal IP: %v", err)
	}

	oldCert, err := reader.GetCertificateFunc()(nil)
	if err != nil {
		t.Fatal(err)
	}

	if err := legacy.rotateCertificate(t.Context()); err != nil {
		t.Fatal(err)
	}

	client.ClearActions()

	if err := reader.EnsureCertificate(t.Context()); err != nil {
		t.Fatal(err)
	}

	newCert, err := reader.GetCertificateFunc()(nil)
	if err != nil {
		t.Fatal(err)
	}

	if bytes.Equal(oldCert.Certificate[0], newCert.Certificate[0]) {
		t.Fatal("controller did not reload operator certificate")
	}

	for _, action := range client.Actions() {
		if action.GetVerb() != "get" {
			t.Fatalf("read-only controller wrote %s %s", action.GetVerb(), action.GetResource().Resource)
		}
	}
}

func TestReadOnlyCertificateRejectsUntrustedSecretWithoutWrites(t *testing.T) {
	client := fake.NewClientset()

	reader := NewCertManager(Options{
		Clientset: client, Namespace: "unbounded-system", ServiceName: "unbounded-net-controller", ReadOnly: true,
	})
	if err := reader.EnsureCertificate(t.Context()); err == nil {
		t.Fatal("read-only controller fabricated a missing operator Secret")
	}

	for _, action := range client.Actions() {
		if action.GetVerb() != "get" {
			t.Fatalf("controller attempted %s without a trusted Secret", action.GetVerb())
		}
	}
}

func TestReadOnlyNodeTrustReloadsPreviousPublicCA(t *testing.T) {
	client := fake.NewClientset()

	opts := Options{Clientset: client, Namespace: "unbounded-system", ServiceName: "unbounded-net-controller"}
	if err := NewCertManager(opts).EnsureCertificate(t.Context()); err != nil {
		t.Fatal(err)
	}

	secret, err := client.CoreV1().Secrets(opts.Namespace).Get(t.Context(), defaultSecretName, metav1.GetOptions{})
	if err != nil {
		t.Fatal(err)
	}

	previous, _, _, _ := generateTestCA(t, time.Now().Add(-time.Hour), time.Now().Add(24*time.Hour))
	secret.Data["previous-node-ca.crt"] = previous

	secret.Data["previous-node-ca-until"] = []byte(time.Now().Add(time.Hour).Format(time.RFC3339Nano))
	if _, err := client.CoreV1().Secrets(opts.Namespace).Update(t.Context(), secret, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}

	opts.ReadOnly = true

	reader := NewCertManager(opts)
	if err := reader.EnsureCertificate(t.Context()); err != nil {
		t.Fatal(err)
	}

	if want := append(bytes.Clone(secret.Data["ca.crt"]), previous...); !bytes.Equal(reader.NodeCABundle(), want) {
		t.Fatal("previous public CA missing during overlap")
	}

	secret.Data["previous-node-ca-until"] = []byte(time.Now().Add(-time.Second).Format(time.RFC3339Nano))
	if _, err := client.CoreV1().Secrets(opts.Namespace).Update(t.Context(), secret, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}

	if err := reader.EnsureCertificate(t.Context()); err != nil {
		t.Fatal(err)
	}

	if !bytes.Equal(reader.NodeCABundle(), secret.Data["ca.crt"]) {
		t.Fatal("read-only reload retained expired previous trust")
	}
}

func pemBlockForReadOnlyTest(t *testing.T, data []byte) []byte {
	t.Helper()

	block, _ := pem.Decode(data)
	if block == nil {
		t.Fatal("certificate response is not PEM")
	}

	return block.Bytes
}
