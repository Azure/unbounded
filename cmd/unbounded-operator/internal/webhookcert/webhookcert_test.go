// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package webhookcert

import (
	"bytes"
	"context"
	"crypto/x509"
	"encoding/pem"
	"testing"
	"time"

	admissionv1 "k8s.io/api/admissionregistration/v1"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/types"
	clientgoscheme "k8s.io/client-go/kubernetes/scheme"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
)

func manager(c client.Client, now time.Time) *Manager {
	return &Manager{
		Client: c, Reader: c, Namespace: "ns", SecretName: "cert", ServiceName: "svc",
		Now: func() time.Time { return now },
	}
}

func newClient(t *testing.T, objs ...client.Object) client.Client {
	t.Helper()

	scheme := runtime.NewScheme()
	if err := clientgoscheme.AddToScheme(scheme); err != nil {
		t.Fatal(err)
	}

	return fake.NewClientBuilder().WithScheme(scheme).WithObjects(objs...).Build()
}

func leaf(t *testing.T, m *Manager) *x509.Certificate {
	t.Helper()

	cert, err := m.GetCertificate(nil)
	if err != nil {
		t.Fatal(err)
	}

	l, err := x509.ParseCertificate(cert.Certificate[0])
	if err != nil {
		t.Fatal(err)
	}

	return l
}

func secret(t *testing.T, c client.Client) *corev1.Secret {
	t.Helper()

	s := &corev1.Secret{}
	if err := c.Get(context.Background(), client.ObjectKey{Namespace: "ns", Name: "cert"}, s); err != nil {
		t.Fatal(err)
	}

	return s
}

func TestEnsureCreatesAndSharesTheCertificate(t *testing.T) {
	ctx := context.Background()
	c := newClient(t)
	now := time.Now()

	a := manager(c, now)
	if _, err := a.GetCertificate(nil); err == nil {
		t.Fatal("certificate served before Ensure")
	}

	if a.CABundle() != nil {
		t.Fatal("CA before Ensure")
	}

	if err := a.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	// The serving certificate chains to the CA for the Service name.
	block, _ := pem.Decode(a.CABundle())

	ca, err := x509.ParseCertificate(block.Bytes)
	if err != nil {
		t.Fatal(err)
	}

	roots := x509.NewCertPool()
	roots.AddCert(ca)

	l := leaf(t, a)
	if _, err := l.Verify(x509.VerifyOptions{DNSName: "svc.ns.svc", Roots: roots, CurrentTime: now}); err != nil {
		t.Fatal(err)
	}

	// A second replica serves the same certificate and CA.
	b := manager(c, now)
	if err := b.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	if !bytes.Equal(leaf(t, b).Raw, l.Raw) || !bytes.Equal(b.CABundle(), a.CABundle()) {
		t.Fatal("replicas serve different certificates")
	}
}

func TestEnsureRenewsTheServingCertificateFromTheSameCA(t *testing.T) {
	ctx := context.Background()
	c := newClient(t)
	now := time.Now()

	a := manager(c, now)
	if err := a.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	first := leaf(t, a)
	ca := a.CABundle()

	// Not yet due: unchanged.
	b := manager(c, now.Add(servingLifetime-renewBefore-time.Hour))
	if err := b.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	if !bytes.Equal(leaf(t, b).Raw, first.Raw) {
		t.Fatal("renewed too early")
	}

	// Due: a new leaf from the same CA.
	later := manager(c, now.Add(servingLifetime-renewBefore+time.Hour))
	if err := later.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	if bytes.Equal(leaf(t, later).Raw, first.Raw) || !bytes.Equal(later.CABundle(), ca) {
		t.Fatal("serving certificate not renewed from the same CA")
	}

	// Other replicas pick it up on their next refresh.
	a.Now = later.Now
	if err := a.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	if !bytes.Equal(leaf(t, a).Raw, leaf(t, later).Raw) {
		t.Fatal("replica kept the old certificate")
	}
}

func TestEnsureReplacesAnExpiringCA(t *testing.T) {
	ctx := context.Background()
	c := newClient(t)
	now := time.Now()

	a := manager(c, now)
	if err := a.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	ca := a.CABundle()

	// A serving certificate from this CA would outlive it: a new CA.
	later := manager(c, now.Add(caLifetime-servingLifetime+time.Hour))
	if err := later.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	if bytes.Equal(later.CABundle(), ca) {
		t.Fatal("expiring CA kept")
	}

	// The new pair is valid, so the next refresh leaves it alone.
	served := leaf(t, later)
	if err := later.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	if !bytes.Equal(leaf(t, later).Raw, served.Raw) {
		t.Fatal("reissued a valid certificate")
	}
}

func TestEnsureReplacesAnUnusableSecret(t *testing.T) {
	ctx := context.Background()
	c := newClient(t, &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Namespace: "ns", Name: "cert"},
		Data:       map[string][]byte{keyCACert: []byte("junk")},
	})

	m := manager(c, time.Now())
	if err := m.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	if len(m.CABundle()) == 0 || len(secret(t, c).Data[keyServingKey]) == 0 {
		t.Fatal("secret not reissued")
	}
}

func TestCABundleIsSetOnEveryWebhook(t *testing.T) {
	ctx := context.Background()
	mwc := &admissionv1.MutatingWebhookConfiguration{
		ObjectMeta: metav1.ObjectMeta{Name: "hooks"},
		Webhooks: []admissionv1.MutatingWebhook{
			{Name: "a.example", ClientConfig: admissionv1.WebhookClientConfig{CABundle: []byte("stale")}},
			{Name: "b.example"},
		},
	}
	c := newClient(t, mwc)
	m := manager(c, time.Now())
	r := &CABundleReconciler{Client: c, Manager: m, Configuration: "hooks"}
	req := ctrl.Request{NamespacedName: types.NamespacedName{Name: "hooks"}}

	// Before the certificate is loaded it waits.
	res, err := r.Reconcile(ctx, req)
	if err != nil || res.RequeueAfter == 0 {
		t.Fatalf("%v %v", res, err)
	}

	if err := m.Ensure(ctx); err != nil {
		t.Fatal(err)
	}

	// It rechecks later, since a CA replaced elsewhere does not touch the
	// configuration.
	if res, err := r.Reconcile(ctx, req); err != nil || res.RequeueAfter == 0 {
		t.Fatalf("%v %v", res, err)
	}

	got := &admissionv1.MutatingWebhookConfiguration{}
	if err := c.Get(ctx, client.ObjectKey{Name: "hooks"}, got); err != nil {
		t.Fatal(err)
	}

	for _, w := range got.Webhooks {
		if !bytes.Equal(w.ClientConfig.CABundle, m.CABundle()) {
			t.Fatalf("%s: caBundle not set", w.Name)
		}
	}

	// A missing configuration is not an error.
	if _, err := r.Reconcile(ctx, ctrl.Request{NamespacedName: types.NamespacedName{Name: "absent"}}); err != nil {
		t.Fatal(err)
	}
}
