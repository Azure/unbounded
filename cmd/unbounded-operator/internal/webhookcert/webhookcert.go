// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package webhookcert keeps the serving certificate of the operator's
// admission webhook. Like the net controller's certificate manager, it
// generates a self-signed CA and a serving certificate signed by it, keeps
// both in a Secret so every replica and every restart serves the same
// certificate, and injects the CA into the webhook configuration's caBundle.
// The serving certificate is reissued from the same CA before it expires.
package webhookcert

import (
	"bytes"
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"errors"
	"fmt"
	"math/big"
	"sync/atomic"
	"time"

	admissionv1 "k8s.io/api/admissionregistration/v1"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/predicate"
)

const (
	caLifetime      = 10 * 365 * 24 * time.Hour
	servingLifetime = 365 * 24 * time.Hour
	// renewBefore reissues the serving certificate when less is left.
	renewBefore = 30 * 24 * time.Hour
	// refresh is how often every replica rereads the Secret, so a
	// certificate another replica reissued is served within this time.
	refresh = 5 * time.Minute

	keyCACert      = "ca.crt"
	keyCAKey       = "ca.key"
	keyServingCert = "tls.crt"
	keyServingKey  = "tls.key"
)

// Manager loads, creates, and renews the serving certificate.
type Manager struct {
	// Client writes the Secret. Reader reads it uncached.
	Client client.Client
	Reader client.Reader
	// Namespace holds the Secret and the webhook Service.
	Namespace string
	// SecretName names the Secret holding the CA and serving key pairs.
	SecretName string
	// ServiceName is the webhook Service the certificate is issued for.
	ServiceName string
	// Now returns the current time. Defaults to time.Now.
	Now func() time.Time

	serving atomic.Pointer[tls.Certificate]
	ca      atomic.Pointer[[]byte]
}

func (m *Manager) now() time.Time {
	if m.Now != nil {
		return m.Now()
	}

	return time.Now()
}

// GetCertificate serves the current certificate, for tls.Config.
func (m *Manager) GetCertificate(*tls.ClientHelloInfo) (*tls.Certificate, error) {
	cert := m.serving.Load()
	if cert == nil {
		return nil, errors.New("webhook serving certificate not loaded")
	}

	return cert, nil
}

// CABundle returns the PEM CA certificate, or nil before Ensure succeeded.
func (m *Manager) CABundle() []byte {
	if ca := m.ca.Load(); ca != nil {
		return *ca
	}

	return nil
}

// Ensure loads the key pairs from the Secret, creating the Secret or
// reissuing the serving certificate when needed. Replicas race safely: a
// lost create or update is resolved by reading the winner's Secret.
func (m *Manager) Ensure(ctx context.Context) error {
	for range 3 {
		secret := &corev1.Secret{}

		err := m.Reader.Get(ctx, client.ObjectKey{Namespace: m.Namespace, Name: m.SecretName}, secret)
		if apierrors.IsNotFound(err) {
			data, err := m.issue(nil, nil)
			if err != nil {
				return err
			}

			secret = &corev1.Secret{
				ObjectMeta: metav1.ObjectMeta{Namespace: m.Namespace, Name: m.SecretName},
				Type:       corev1.SecretTypeOpaque,
				Data:       data,
			}

			err = m.Client.Create(ctx, secret)
			if apierrors.IsAlreadyExists(err) {
				continue
			}

			if err != nil {
				return fmt.Errorf("create webhook certificate Secret: %w", err)
			}

			return m.load(secret.Data)
		}

		if err != nil {
			return fmt.Errorf("read webhook certificate Secret: %w", err)
		}

		if m.valid(secret.Data) {
			return m.load(secret.Data)
		}

		ca, caKey, err := parseCA(secret.Data)
		if err != nil || ca.NotAfter.Sub(m.now()) <= servingLifetime {
			// Unusable or expiring CA: start over with a new one.
			ca, caKey = nil, nil
		}

		data, err := m.issue(ca, caKey)
		if err != nil {
			return err
		}

		secret.Data = data

		err = m.Client.Update(ctx, secret)
		if apierrors.IsConflict(err) {
			continue
		}

		if err != nil {
			return fmt.Errorf("update webhook certificate Secret: %w", err)
		}

		return m.load(secret.Data)
	}

	return errors.New("webhook certificate Secret kept changing")
}

// valid reports whether data holds a usable CA and a serving certificate it
// signed for this Service, with more than renewBefore left.
func (m *Manager) valid(data map[string][]byte) bool {
	ca, _, err := parseCA(data)
	if err != nil {
		return false
	}

	pair, err := tls.X509KeyPair(data[keyServingCert], data[keyServingKey])
	if err != nil || len(pair.Certificate) == 0 {
		return false
	}

	leaf, err := x509.ParseCertificate(pair.Certificate[0])
	if err != nil {
		return false
	}

	roots := x509.NewCertPool()
	roots.AddCert(ca)

	now := m.now()
	_, err = leaf.Verify(x509.VerifyOptions{
		DNSName:     m.dnsNames()[2],
		Roots:       roots,
		CurrentTime: now,
		KeyUsages:   []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	})

	return err == nil && leaf.NotAfter.Sub(now) > renewBefore && ca.NotAfter.Sub(now) > servingLifetime
}

func (m *Manager) load(data map[string][]byte) error {
	pair, err := tls.X509KeyPair(data[keyServingCert], data[keyServingKey])
	if err != nil {
		return fmt.Errorf("load webhook serving certificate: %w", err)
	}

	ca := bytes.Clone(data[keyCACert])

	m.serving.Store(&pair)
	m.ca.Store(&ca)

	return nil
}

func (m *Manager) dnsNames() []string {
	svc := m.ServiceName
	ns := m.Namespace

	return []string{svc, svc + "." + ns, svc + "." + ns + ".svc", svc + "." + ns + ".svc.cluster.local"}
}

// issue returns Secret data with a new serving certificate signed by ca, or
// by a new CA when ca is nil.
func (m *Manager) issue(ca *x509.Certificate, caKey *ecdsa.PrivateKey) (map[string][]byte, error) {
	now := m.now()

	if ca == nil {
		key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
		if err != nil {
			return nil, err
		}

		template := &x509.Certificate{
			SerialNumber:          serial(),
			Subject:               pkix.Name{CommonName: m.ServiceName + " webhook CA"},
			NotBefore:             now.Add(-time.Minute),
			NotAfter:              now.Add(caLifetime),
			IsCA:                  true,
			BasicConstraintsValid: true,
			MaxPathLenZero:        true,
			KeyUsage:              x509.KeyUsageCertSign | x509.KeyUsageCRLSign,
		}

		der, err := x509.CreateCertificate(rand.Reader, template, template, &key.PublicKey, key)
		if err != nil {
			return nil, err
		}

		if ca, err = x509.ParseCertificate(der); err != nil {
			return nil, err
		}

		caKey = key
	}

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return nil, err
	}

	template := &x509.Certificate{
		SerialNumber: serial(),
		Subject:      pkix.Name{CommonName: m.dnsNames()[2]},
		DNSNames:     m.dnsNames(),
		NotBefore:    now.Add(-time.Minute),
		NotAfter:     now.Add(servingLifetime),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	}

	der, err := x509.CreateCertificate(rand.Reader, template, ca, &key.PublicKey, caKey)
	if err != nil {
		return nil, err
	}

	caKeyDER, err := x509.MarshalECPrivateKey(caKey)
	if err != nil {
		return nil, err
	}

	keyDER, err := x509.MarshalECPrivateKey(key)
	if err != nil {
		return nil, err
	}

	return map[string][]byte{
		keyCACert:      pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: ca.Raw}),
		keyCAKey:       pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: caKeyDER}),
		keyServingCert: pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}),
		keyServingKey:  pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: keyDER}),
	}, nil
}

func parseCA(data map[string][]byte) (*x509.Certificate, *ecdsa.PrivateKey, error) {
	certBlock, _ := pem.Decode(data[keyCACert])
	keyBlock, _ := pem.Decode(data[keyCAKey])

	if certBlock == nil || keyBlock == nil {
		return nil, nil, errors.New("missing CA")
	}

	ca, err := x509.ParseCertificate(certBlock.Bytes)
	if err != nil {
		return nil, nil, err
	}

	key, err := x509.ParseECPrivateKey(keyBlock.Bytes)
	if err != nil {
		return nil, nil, err
	}

	if !ca.IsCA || !key.PublicKey.Equal(ca.PublicKey) {
		return nil, nil, errors.New("CA key does not match its certificate")
	}

	return ca, key, nil
}

func serial() *big.Int {
	n, err := rand.Int(rand.Reader, new(big.Int).Lsh(big.NewInt(1), 127))
	if err != nil {
		panic(err)
	}

	return n.Add(n, big.NewInt(1))
}

// Start rereads and renews the certificate until ctx ends. It runs on every
// replica, since every replica serves the webhook.
func (m *Manager) Start(ctx context.Context) error {
	ticker := time.NewTicker(refresh)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			return nil
		case <-ticker.C:
			if err := m.Ensure(ctx); err != nil {
				ctrl.Log.WithName("webhookcert").Error(err, "refresh webhook certificate")
			}
		}
	}
}

// NeedLeaderElection is false: every replica serves and must refresh.
func (m *Manager) NeedLeaderElection() bool { return false }

// CABundleReconciler sets the caBundle of every webhook in the named
// MutatingWebhookConfiguration to the Manager's CA.
type CABundleReconciler struct {
	Client  client.Client
	Manager *Manager
	// Configuration names the MutatingWebhookConfiguration.
	Configuration string
}

// Reconcile patches caBundle where it differs.
func (r *CABundleReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	ca := r.Manager.CABundle()
	if len(ca) == 0 {
		return ctrl.Result{RequeueAfter: 5 * time.Second}, nil
	}

	mwc := &admissionv1.MutatingWebhookConfiguration{}
	if err := r.Client.Get(ctx, req.NamespacedName, mwc); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	original := mwc.DeepCopy()
	changed := false

	for i := range mwc.Webhooks {
		if !bytes.Equal(mwc.Webhooks[i].ClientConfig.CABundle, ca) {
			mwc.Webhooks[i].ClientConfig.CABundle = ca
			changed = true
		}
	}

	// Recheck after the certificate refresh interval: a CA that another
	// replica replaced does not change this configuration.
	if !changed {
		return ctrl.Result{RequeueAfter: refresh}, nil
	}

	return ctrl.Result{RequeueAfter: refresh}, r.Client.Patch(ctx, mwc, client.MergeFrom(original))
}

// SetupWithManager watches only the named configuration.
func (r *CABundleReconciler) SetupWithManager(mgr ctrl.Manager) error {
	return ctrl.NewControllerManagedBy(mgr).
		Named("webhook-ca-bundle").
		For(&admissionv1.MutatingWebhookConfiguration{}, builder.WithPredicates(predicate.NewPredicateFuncs(func(obj client.Object) bool {
			return obj.GetName() == r.Configuration
		}))).
		Complete(r)
}
