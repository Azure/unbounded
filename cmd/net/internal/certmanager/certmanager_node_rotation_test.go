// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package certmanager

import (
	"crypto/x509"
	"net"
	"testing"
	"time"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes/fake"
)

func TestNodeCABundleOverlapsRotationAndExpires(t *testing.T) {
	ctx := t.Context()
	cm := NewCertManager(Options{Namespace: "kube-system", ServiceName: "test-svc"})
	oldPEM, oldKeyPEM, oldCA, oldKey := generateTestCA(t,
		time.Now().Add(-time.Hour), time.Now().Add(180*24*time.Hour))
	servingPEM, servingKey := generateTestCert(t, oldCA, oldKey, cm.dnsNames(),
		time.Now().Add(-time.Hour), time.Now().Add(24*time.Hour))
	nodePEM, _ := generateTestCertWithIPs(t, oldCA, oldKey, nil, []net.IP{net.ParseIP("127.0.0.1")},
		time.Now().Add(-time.Hour), time.Now().Add(24*time.Hour))

	oldNode, err := parseCertPEM(nodePEM)
	if err != nil {
		t.Fatal(err)
	}

	client := fake.NewClientset(&corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Name: defaultSecretName, Namespace: "kube-system"},
		Data: map[string][]byte{
			"tls.crt": servingPEM, "tls.key": servingKey,
			"ca.crt": oldPEM, "ca.key": oldKeyPEM,
		},
	})

	cm.clientset = client
	if err := cm.EnsureCertificate(ctx); err != nil {
		t.Fatal(err)
	}

	if string(cm.CABundle()) == string(oldPEM) {
		t.Fatal("near-expiry CA was not rotated")
	}

	verifyOld := func(bundle []byte) error {
		roots := x509.NewCertPool()
		if !roots.AppendCertsFromPEM(bundle) {
			t.Fatal("missing CA")
		}

		_, err := oldNode.Verify(x509.VerifyOptions{
			Roots: roots, DNSName: "127.0.0.1",
			KeyUsages: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		})

		return err
	}
	if err := verifyOld(cm.NodeCABundle()); err != nil {
		t.Fatalf("old node cert rejected during rotation overlap: %v", err)
	}

	if err := verifyOld(cm.CABundle()); err == nil {
		t.Fatal("current CA unexpectedly verifies old node cert")
	}

	secret, err := client.CoreV1().Secrets("kube-system").Get(ctx, defaultSecretName, metav1.GetOptions{})
	if err != nil {
		t.Fatal(err)
	}

	if len(secret.Data["previous-node-ca.crt"]) == 0 || len(secret.Data["previous-node-ca-until"]) == 0 ||
		len(secret.Data["previous-node-ca.key"]) != 0 {
		t.Fatal("previous public CA was not persisted without its private key")
	}

	restarted := NewCertManager(Options{Clientset: client, Namespace: "kube-system", ServiceName: "test-svc"})
	if err := restarted.EnsureCertificate(ctx); err != nil {
		t.Fatal(err)
	}

	if err := verifyOld(restarted.NodeCABundle()); err != nil {
		t.Fatalf("old node cert rejected after controller restart: %v", err)
	}

	restarted.previousNodeCA.Store(&previousNodeCA{certPEM: oldPEM, until: time.Now().Add(-time.Second)})

	if err := verifyOld(restarted.NodeCABundle()); err == nil {
		t.Fatal("expired CA overlap still trusted old node cert")
	}

	secret.Data["previous-node-ca-until"] = []byte(time.Now().Add(-time.Second).Format(time.RFC3339Nano))
	if _, err := client.CoreV1().Secrets("kube-system").Update(ctx, secret, metav1.UpdateOptions{}); err != nil {
		t.Fatal(err)
	}

	expired := NewCertManager(Options{Clientset: client, Namespace: "kube-system", ServiceName: "test-svc"})
	if err := expired.EnsureCertificate(ctx); err != nil {
		t.Fatal(err)
	}

	if err := verifyOld(expired.NodeCABundle()); err == nil {
		t.Fatal("restarted controller trusted an expired previous CA")
	}
}
