// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package certmanager loads TLS material from the operator-owned serving
// Secret and signs node certificates using its CA key. Legacy rotation is
// retained for existing callers; the controller runs with ReadOnly enabled.
package certmanager

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/rsa"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"fmt"
	"math/big"
	"net"
	"slices"
	"sync"
	"sync/atomic"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes"
	"k8s.io/klog/v2"

	"github.com/Azure/unbounded/cmd/net/internal/authn"
)

const (
	defaultSecretName    = "unbounded-net-serving-cert"
	defaultCAConfigMap   = "unbounded-net-serving-ca"
	rotationThreshold    = 30 * 24 * time.Hour  // rotate server cert when within 30 days of expiry
	caRotationThreshold  = 365 * 24 * time.Hour // rotate CA when within 1 year of expiry
	nodeCAOverlap        = 2 * time.Hour
	monitorInterval      = 5 * time.Minute
	caValidityDuration   = 10 * 365 * 24 * time.Hour // 10 years
	certValidityDuration = 365 * 24 * time.Hour      // 1 year
)

// Options configures the CertManager.
type Options struct {
	Clientset   kubernetes.Interface
	Namespace   string // e.g. "kube-system"
	ServiceName string // e.g. "unbounded-net-controller"
	SecretName  string // defaults to "unbounded-net-serving-cert"
	CAConfigMap string // defaults to "unbounded-net-serving-ca"
	ReadOnly    bool   // operator owns certificate and CA publication
}

// CertManager manages a self-signed CA and uses it to issue serving
// certificates for the controller. The CA and server key material are
// persisted in a Kubernetes Secret so they survive restarts. The CA
// public certificate is published in a ConfigMap for node agents.
// When the server certificate is within 30 days of expiry it is
// re-issued using the same CA. An HMAC signing key is also stored in
// the Secret for token issuance; the key is generated once and preserved
// across certificate rotations.
type CertManager struct {
	clientset      kubernetes.Interface
	namespace      string
	serviceName    string
	secretName     string
	caConfigMap    string
	readOnly       bool
	certValue      atomic.Value // holds *tls.Certificate
	caBundle       atomic.Value // holds []byte (PEM-encoded CA cert)
	previousNodeCA atomic.Pointer[previousNodeCA]
	hmacKey        atomic.Value // holds []byte (HMAC signing key)

	serviceIPsMu           sync.Mutex
	lastObservedServiceIPs []string
	serviceIPsObserved     bool
}

type previousNodeCA struct {
	certPEM []byte
	until   time.Time
}

// NewCertManager creates a new CertManager with the given options, applying
// defaults where needed.
func NewCertManager(opts Options) *CertManager {
	secretName := opts.SecretName
	if secretName == "" {
		secretName = defaultSecretName
	}

	caConfigMap := opts.CAConfigMap
	if caConfigMap == "" {
		caConfigMap = defaultCAConfigMap
	}

	return &CertManager{
		clientset:   opts.Clientset,
		namespace:   opts.Namespace,
		serviceName: opts.ServiceName,
		secretName:  secretName,
		caConfigMap: caConfigMap,
		readOnly:    opts.ReadOnly,
	}
}

// EnsureCertificate loads the serving certificate from the Kubernetes Secret,
// validates it, and rotates it if missing, expired, or expiring soon. It also
// ensures the CA certificate is published to the ConfigMap.
func (cm *CertManager) EnsureCertificate(ctx context.Context) error {
	if cm.readOnly {
		return cm.loadOperatorCertificate(ctx)
	}

	secret, err := cm.clientset.CoreV1().Secrets(cm.namespace).Get(ctx, cm.secretName, metav1.GetOptions{})
	if err != nil {
		if !apierrors.IsNotFound(err) {
			return fmt.Errorf("failed to get secret %s/%s: %w", cm.namespace, cm.secretName, err)
		}

		klog.Infof("Secret %s/%s not found, rotating certificate", cm.namespace, cm.secretName)

		return cm.rotateCertificate(ctx)
	}

	certPEM := secret.Data["tls.crt"]
	keyPEM := secret.Data["tls.key"]
	caCertPEM := secret.Data["ca.crt"]
	caKeyPEM := secret.Data["ca.key"]

	if len(certPEM) == 0 || len(keyPEM) == 0 {
		klog.Infof("Secret %s/%s missing tls.crt or tls.key, rotating certificate", cm.namespace, cm.secretName)
		return cm.rotateCertificate(ctx)
	}

	tlsCert, err := tls.X509KeyPair(certPEM, keyPEM)
	if err != nil {
		klog.Warningf("Failed to parse certificate from secret: %v, rotating", err)
		return cm.rotateCertificate(ctx)
	}

	leaf, err := x509.ParseCertificate(tlsCert.Certificate[0])
	if err != nil {
		klog.Warningf("Failed to parse x509 certificate: %v, rotating", err)
		return cm.rotateCertificate(ctx)
	}

	if !cm.validateCertificate(leaf, cm.currentServiceIPs(ctx)) {
		klog.Infof("Server certificate validation failed, rotating")
		return cm.rotateCertificate(ctx)
	}

	// Validate the CA cert is present and not expired.
	if len(caCertPEM) == 0 || len(caKeyPEM) == 0 {
		klog.Infof("Secret %s/%s missing ca.crt or ca.key, rotating certificate", cm.namespace, cm.secretName)
		return cm.rotateCertificate(ctx)
	}

	caCert, err := parseCertPEM(caCertPEM)
	if err != nil {
		klog.Warningf("Failed to parse CA certificate: %v, rotating", err)
		return cm.rotateCertificate(ctx)
	}

	if time.Until(caCert.NotAfter) <= caRotationThreshold {
		klog.Infof("CA certificate expires within rotation threshold, rotating")
		return cm.rotateCertificate(ctx)
	}

	cm.certValue.Store(&tlsCert)
	cm.caBundle.Store(append([]byte(nil), caCertPEM...))
	cm.previousNodeCA.Store(previousCAFromSecret(secret, caCertPEM))

	// Load HMAC signing key from the Secret.
	hmacKeyData := secret.Data["hmac.key"]
	if len(hmacKeyData) >= authn.HMACKeySize {
		cm.hmacKey.Store(append([]byte(nil), hmacKeyData...))
		klog.Infof("Loaded HMAC signing key from secret %s/%s", cm.namespace, cm.secretName)
	} else {
		klog.Warningf("Secret %s/%s missing or short hmac.key, will generate on next rotation", cm.namespace, cm.secretName)
		// Force rotation so the HMAC key gets generated and stored.
		return cm.rotateCertificate(ctx)
	}

	klog.Infof("Loaded existing serving certificate from secret %s/%s (expires %s)",
		cm.namespace, cm.secretName, leaf.NotAfter.Format(time.RFC3339))

	// Ensure the CA ConfigMap is published (in case it was deleted).
	if err := cm.publishCA(ctx, caCertPEM); err != nil {
		return fmt.Errorf("failed to publish CA ConfigMap: %w", err)
	}

	return nil
}

// loadOperatorCertificate accepts only a valid serving certificate signed by
// the CA in the Secret. The operator alone creates and renews that Secret.
func (cm *CertManager) loadOperatorCertificate(ctx context.Context) error {
	secret, err := cm.clientset.CoreV1().Secrets(cm.namespace).Get(ctx, cm.secretName, metav1.GetOptions{})
	if err != nil {
		return fmt.Errorf("get serving certificate: %w", err)
	}

	cert, err := tls.X509KeyPair(secret.Data["tls.crt"], secret.Data["tls.key"])
	if err != nil {
		return fmt.Errorf("parse serving certificate: %w", err)
	}

	leaf, err := x509.ParseCertificate(cert.Certificate[0])
	if err != nil {
		return fmt.Errorf("parse serving certificate leaf: %w", err)
	}

	ca, err := parseCertPEM(secret.Data["ca.crt"])
	if err != nil {
		return fmt.Errorf("parse serving CA: %w", err)
	}

	roots := x509.NewCertPool()
	if !ca.IsCA || !roots.AppendCertsFromPEM(secret.Data["ca.crt"]) {
		return fmt.Errorf("invalid serving CA")
	}

	caKey, err := parseRSAKeyPEM(secret.Data["ca.key"])
	if err != nil {
		return fmt.Errorf("parse serving CA key: %w", err)
	}

	caPublic, ok := ca.PublicKey.(*rsa.PublicKey)
	if !ok || caPublic.E != caKey.E || caPublic.N.Cmp(caKey.N) != 0 {
		return fmt.Errorf("serving CA key does not match its certificate")
	}

	if _, err := leaf.Verify(x509.VerifyOptions{
		Roots: roots, DNSName: cm.dnsNames()[0],
		KeyUsages: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	}); err != nil {
		return fmt.Errorf("verify serving certificate: %w", err)
	}

	if len(secret.Data["hmac.key"]) < authn.HMACKeySize {
		return fmt.Errorf("serving Secret has no valid HMAC key")
	}

	cm.certValue.Store(&cert)
	cm.caBundle.Store(bytes.Clone(secret.Data["ca.crt"]))
	cm.previousNodeCA.Store(previousCAFromSecret(secret, secret.Data["ca.crt"]))
	cm.hmacKey.Store(bytes.Clone(secret.Data["hmac.key"]))

	return nil
}

// GetCertificateFunc returns a function suitable for tls.Config.GetCertificate
// that reads the current certificate from the atomic value.
func (cm *CertManager) GetCertificateFunc() func(*tls.ClientHelloInfo) (*tls.Certificate, error) {
	return func(_ *tls.ClientHelloInfo) (*tls.Certificate, error) {
		cert, ok := cm.certValue.Load().(*tls.Certificate)
		if !ok || cert == nil {
			return nil, fmt.Errorf("no serving certificate available")
		}

		return cert, nil
	}
}

// CABundle returns the PEM-encoded CA certificate. This is used to inject
// caBundle into webhook and APIService configurations so the API server
// can verify the controller's self-signed serving certificate.
func (cm *CertManager) CABundle() []byte {
	if b, ok := cm.caBundle.Load().([]byte); ok {
		return b
	}

	return nil
}

// NodeCABundle temporarily accepts the previous serving CA while node agents
// receive the updated projected ConfigMap and replace their serving certificates.
func (cm *CertManager) NodeCABundle() []byte {
	current := cm.CABundle()
	if len(current) == 0 {
		return nil
	}

	bundle := append([]byte(nil), current...)
	if previous := cm.previousNodeCA.Load(); previous != nil && time.Now().Before(previous.until) {
		bundle = append(bundle, previous.certPEM...)
	}

	return bundle
}

func previousCAFromSecret(secret *corev1.Secret, current []byte) *previousNodeCA {
	if secret == nil || bytes.Equal(secret.Data["previous-node-ca.crt"], current) {
		return nil
	}

	until, err := time.Parse(time.RFC3339Nano, string(secret.Data["previous-node-ca-until"]))
	if err != nil || !time.Now().Before(until) {
		return nil
	}

	certPEM := secret.Data["previous-node-ca.crt"]

	cert, err := parseCertPEM(certPEM)
	if err != nil || !cert.IsCA || !time.Now().Before(cert.NotAfter) {
		return nil
	}

	return &previousNodeCA{certPEM: append([]byte(nil), certPEM...), until: until}
}

// SignNodeCSR issues a short-lived serving certificate for the requested node.
// The caller must authenticate and authorize the node before calling this method.
// SANs come exclusively from the Kubernetes Node, never from the CSR.
func (cm *CertManager) SignNodeCSR(ctx context.Context, nodeName string, csrPEM []byte) ([]byte, error) {
	block, rest := pem.Decode(csrPEM)
	if block == nil || block.Type != "CERTIFICATE REQUEST" || len(rest) != 0 {
		return nil, fmt.Errorf("invalid certificate request")
	}

	request, err := x509.ParseCertificateRequest(block.Bytes)
	if err != nil {
		return nil, fmt.Errorf("parse certificate request: %w", err)
	}

	if err := request.CheckSignature(); err != nil {
		return nil, fmt.Errorf("verify certificate request: %w", err)
	}

	node, err := cm.clientset.CoreV1().Nodes().Get(ctx, nodeName, metav1.GetOptions{})
	if err != nil {
		return nil, fmt.Errorf("get node: %w", err)
	}

	var ips []net.IP

	for _, address := range node.Status.Addresses {
		if address.Type == corev1.NodeInternalIP {
			if ip := net.ParseIP(address.Address); ip != nil {
				ips = append(ips, ip)
			}
		}
	}

	if len(ips) == 0 {
		return nil, fmt.Errorf("node has no valid internal IP")
	}

	secret, err := cm.clientset.CoreV1().Secrets(cm.namespace).Get(ctx, cm.secretName, metav1.GetOptions{})
	if err != nil {
		return nil, fmt.Errorf("get serving CA: %w", err)
	}
	// Do not sign with a stale CA while another replica rotates the Secret.
	if !bytes.Equal(secret.Data["ca.crt"], cm.CABundle()) {
		return nil, fmt.Errorf("serving CA changed; retry after rotation")
	}

	caCert, err := parseCertPEM(secret.Data["ca.crt"])
	if err != nil {
		return nil, err
	}

	caKey, err := parseRSAKeyPEM(secret.Data["ca.key"])
	if err != nil {
		return nil, err
	}

	serial, err := randomSerialNumber()
	if err != nil {
		return nil, err
	}

	now := time.Now()
	cert := &x509.Certificate{
		SerialNumber:          serial,
		Subject:               pkix.Name{CommonName: "unbounded-net-node:" + nodeName},
		IPAddresses:           ips,
		NotBefore:             now.Add(-5 * time.Minute),
		NotAfter:              now.Add(24 * time.Hour),
		KeyUsage:              x509.KeyUsageDigitalSignature,
		ExtKeyUsage:           []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		BasicConstraintsValid: true,
	}

	der, err := x509.CreateCertificate(rand.Reader, cert, caCert, request.PublicKey, caKey)
	if err != nil {
		return nil, fmt.Errorf("sign node certificate: %w", err)
	}

	return pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}), nil
}

// HMACKey returns the HMAC signing key stored in the serving Secret. The
// key is generated once during the first certificate rotation and preserved
// across subsequent rotations so that outstanding tokens remain valid.
func (cm *CertManager) HMACKey() []byte {
	if b, ok := cm.hmacKey.Load().([]byte); ok {
		return b
	}

	return nil
}

// RunRotationMonitor reloads operator-owned serving certificates periodically.
// Legacy instances also rotate certificates when they are nearing expiry.
func (cm *CertManager) RunRotationMonitor(ctx context.Context) {
	ticker := time.NewTicker(monitorInterval)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			klog.Infof("Certificate rotation monitor stopped")
			return
		case <-ticker.C:
			if cm.readOnly {
				if err := cm.EnsureCertificate(ctx); err != nil {
					klog.Errorf("Failed to reload operator serving certificate: %v", err)
				}

				continue
			}

			cert, ok := cm.certValue.Load().(*tls.Certificate)
			if !ok || cert == nil {
				klog.Warningf("No certificate loaded, attempting rotation")

				if err := cm.rotateCertificate(ctx); err != nil {
					klog.Errorf("Certificate rotation failed: %v", err)
				}

				continue
			}

			leaf, err := x509.ParseCertificate(cert.Certificate[0])
			if err != nil {
				klog.Errorf("Failed to parse current certificate: %v", err)
				continue
			}

			if !cm.validateCertificate(leaf, cm.currentServiceIPs(ctx)) {
				klog.Infof("Certificate needs rotation, initiating")

				if err := cm.rotateCertificate(ctx); err != nil {
					klog.Errorf("Certificate rotation failed: %v", err)
				}
			}
		}
	}
}

// rotateCertificate loads or generates a CA, issues a new server certificate,
// stores everything in the Secret, publishes the CA to the ConfigMap, and
// updates the in-memory atomic value.
func (cm *CertManager) rotateCertificate(ctx context.Context) error {
	caKey, caCert, caCertPEM, caKeyPEM, err := cm.loadOrCreateCA(ctx)
	if err != nil {
		return fmt.Errorf("failed to load or create CA: %w", err)
	}

	// Generate a new server key.
	serverKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		return fmt.Errorf("failed to generate server RSA key: %w", err)
	}

	serialNumber, err := randomSerialNumber()
	if err != nil {
		return fmt.Errorf("failed to generate serial number: %w", err)
	}

	now := time.Now()
	// Look up current service IPs for IP SANs. Failures are non-fatal -
	// the cert will still have DNS SANs and will work for DNS-based access.
	ipSANs, ipErr := cm.serviceIPs(ctx)
	if ipErr != nil {
		klog.Warningf("Could not look up service IPs for certificate SANs: %v", ipErr)
	}

	serverTemplate := &x509.Certificate{
		SerialNumber: serialNumber,
		Subject: pkix.Name{
			CommonName: fmt.Sprintf("%s.%s.svc", cm.serviceName, cm.namespace),
		},
		DNSNames:              cm.dnsNames(),
		IPAddresses:           ipSANs,
		NotBefore:             now.Add(-1 * time.Hour),
		NotAfter:              now.Add(certValidityDuration),
		KeyUsage:              x509.KeyUsageDigitalSignature | x509.KeyUsageKeyEncipherment,
		ExtKeyUsage:           []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		BasicConstraintsValid: true,
	}

	serverCertDER, err := x509.CreateCertificate(rand.Reader, serverTemplate, caCert, &serverKey.PublicKey, caKey)
	if err != nil {
		return fmt.Errorf("failed to sign server certificate: %w", err)
	}

	serverCertPEM := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: serverCertDER})
	serverKeyPEM := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(serverKey),
	})

	tlsCert, err := tls.X509KeyPair(serverCertPEM, serverKeyPEM)
	if err != nil {
		return fmt.Errorf("failed to build TLS certificate: %w", err)
	}

	// Store CA + server cert and keys in Secret.
	// Preserve or generate the HMAC signing key. The key is created once
	// and reused across certificate rotations so outstanding tokens stay valid.
	var hmacKeyData []byte

	existing, err := cm.clientset.CoreV1().Secrets(cm.namespace).Get(ctx, cm.secretName, metav1.GetOptions{})
	if err == nil && len(existing.Data["hmac.key"]) >= authn.HMACKeySize {
		hmacKeyData = existing.Data["hmac.key"]

		klog.Infof("Preserving existing HMAC signing key from secret %s/%s", cm.namespace, cm.secretName)
	} else {
		hmacKeyData, err = authn.GenerateHMACKey()
		if err != nil {
			return fmt.Errorf("failed to generate HMAC key: %w", err)
		}

		klog.Infof("Generated new HMAC signing key for secret %s/%s", cm.namespace, cm.secretName)
	}

	secret := &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{
			Name:      cm.secretName,
			Namespace: cm.namespace,
		},
		Type: corev1.SecretTypeTLS,
		Data: map[string][]byte{
			"tls.crt":  serverCertPEM,
			"tls.key":  serverKeyPEM,
			"ca.crt":   caCertPEM,
			"ca.key":   caKeyPEM,
			"hmac.key": hmacKeyData,
		},
	}

	// Re-fetch existing secret for update (the earlier Get may have
	// been a not-found or the data reference could be stale after building
	// the new secret struct).
	existing, err = cm.clientset.CoreV1().Secrets(cm.namespace).Get(ctx, cm.secretName, metav1.GetOptions{})
	if err != nil {
		if !apierrors.IsNotFound(err) {
			return fmt.Errorf("failed to check for existing secret: %w", err)
		}

		_, err = cm.clientset.CoreV1().Secrets(cm.namespace).Create(ctx, secret, metav1.CreateOptions{})
		if err != nil {
			return fmt.Errorf("failed to create secret %s/%s: %w", cm.namespace, cm.secretName, err)
		}

		klog.Infof("Created secret %s/%s with new serving certificate", cm.namespace, cm.secretName)
	} else {
		if !bytes.Equal(existing.Data["ca.crt"], caCertPEM) {
			oldCert, parseErr := parseCertPEM(existing.Data["ca.crt"])
			if parseErr == nil && oldCert.IsCA && time.Now().Before(oldCert.NotAfter) {
				until := time.Now().Add(nodeCAOverlap)
				if oldCert.NotAfter.Before(until) {
					until = oldCert.NotAfter
				}

				secret.Data["previous-node-ca.crt"] = existing.Data["ca.crt"]
				secret.Data["previous-node-ca-until"] = []byte(until.Format(time.RFC3339Nano))
			}
		} else if previous := previousCAFromSecret(existing, caCertPEM); previous != nil {
			secret.Data["previous-node-ca.crt"] = previous.certPEM
			secret.Data["previous-node-ca-until"] = []byte(previous.until.Format(time.RFC3339Nano))
		}

		existing.Data = secret.Data

		_, err = cm.clientset.CoreV1().Secrets(cm.namespace).Update(ctx, existing, metav1.UpdateOptions{})
		if err != nil {
			return fmt.Errorf("failed to update secret %s/%s: %w", cm.namespace, cm.secretName, err)
		}

		klog.Infof("Updated secret %s/%s with new serving certificate", cm.namespace, cm.secretName)
	}

	// Publish CA cert (public part only) to ConfigMap.
	if err := cm.publishCA(ctx, caCertPEM); err != nil {
		return fmt.Errorf("failed to publish CA ConfigMap: %w", err)
	}

	cm.certValue.Store(&tlsCert)
	cm.previousNodeCA.Store(previousCAFromSecret(secret, caCertPEM))
	cm.caBundle.Store(append([]byte(nil), caCertPEM...))
	cm.hmacKey.Store(append([]byte(nil), hmacKeyData...))

	return nil
}

// loadOrCreateCA attempts to load an existing CA from the Secret. If the CA is
// missing or expired, a new self-signed CA is generated. It returns the CA
// private key, parsed certificate, and PEM-encoded cert and key.
func (cm *CertManager) loadOrCreateCA(ctx context.Context) (*rsa.PrivateKey, *x509.Certificate, []byte, []byte, error) {
	secret, err := cm.clientset.CoreV1().Secrets(cm.namespace).Get(ctx, cm.secretName, metav1.GetOptions{})
	if err == nil {
		caCertPEM := secret.Data["ca.crt"]

		caKeyPEM := secret.Data["ca.key"]
		if len(caCertPEM) > 0 && len(caKeyPEM) > 0 {
			caCert, certErr := parseCertPEM(caCertPEM)

			caKey, keyErr := parseRSAKeyPEM(caKeyPEM)
			if certErr == nil && keyErr == nil && time.Until(caCert.NotAfter) > caRotationThreshold {
				klog.Infof("Loaded existing CA (expires %s)", caCert.NotAfter.Format(time.RFC3339))
				return caKey, caCert, caCertPEM, caKeyPEM, nil
			}

			if certErr != nil {
				klog.Warningf("Failed to parse existing CA cert: %v", certErr)
			}

			if keyErr != nil {
				klog.Warningf("Failed to parse existing CA key: %v", keyErr)
			}

			if certErr == nil && time.Until(caCert.NotAfter) <= caRotationThreshold {
				klog.Infof("Existing CA expires within rotation threshold, generating new CA")
			}
		}
	}

	klog.Infof("Generating new self-signed CA")

	return cm.generateCA()
}

// generateCA creates a new self-signed CA with a 10-year validity period.
func (cm *CertManager) generateCA() (*rsa.PrivateKey, *x509.Certificate, []byte, []byte, error) {
	caKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		return nil, nil, nil, nil, fmt.Errorf("failed to generate CA key: %w", err)
	}

	serialNumber, err := randomSerialNumber()
	if err != nil {
		return nil, nil, nil, nil, fmt.Errorf("failed to generate serial number: %w", err)
	}

	now := time.Now()
	caTemplate := &x509.Certificate{
		SerialNumber: serialNumber,
		Subject: pkix.Name{
			CommonName: "unbounded-net-ca",
		},
		NotBefore:             now.Add(-1 * time.Hour),
		NotAfter:              now.Add(caValidityDuration),
		KeyUsage:              x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature,
		BasicConstraintsValid: true,
		IsCA:                  true,
		MaxPathLen:            0,
		MaxPathLenZero:        true,
	}

	caCertDER, err := x509.CreateCertificate(rand.Reader, caTemplate, caTemplate, &caKey.PublicKey, caKey)
	if err != nil {
		return nil, nil, nil, nil, fmt.Errorf("failed to create CA certificate: %w", err)
	}

	caCert, err := x509.ParseCertificate(caCertDER)
	if err != nil {
		return nil, nil, nil, nil, fmt.Errorf("failed to parse CA certificate: %w", err)
	}

	caCertPEM := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: caCertDER})
	caKeyPEM := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(caKey),
	})

	klog.Infof("Generated new CA (expires %s)", caCert.NotAfter.Format(time.RFC3339))

	return caKey, caCert, caCertPEM, caKeyPEM, nil
}

// publishCA creates or updates the CA ConfigMap with the CA certificate PEM.
// Only the public certificate is published -- the private key is never stored
// in the ConfigMap.
func (cm *CertManager) publishCA(ctx context.Context, caCertPEM []byte) error {
	configMap := &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name:      cm.caConfigMap,
			Namespace: cm.namespace,
			Labels: map[string]string{
				"app.kubernetes.io/name":      "unbounded-net-controller",
				"app.kubernetes.io/component": "controller",
			},
		},
		Data: map[string]string{
			"ca.crt": string(caCertPEM),
		},
	}

	existing, err := cm.clientset.CoreV1().ConfigMaps(cm.namespace).Get(ctx, cm.caConfigMap, metav1.GetOptions{})
	if err != nil {
		if !apierrors.IsNotFound(err) {
			return fmt.Errorf("failed to check for existing ConfigMap: %w", err)
		}

		_, err = cm.clientset.CoreV1().ConfigMaps(cm.namespace).Create(ctx, configMap, metav1.CreateOptions{})
		if err != nil {
			return fmt.Errorf("failed to create ConfigMap %s/%s: %w", cm.namespace, cm.caConfigMap, err)
		}

		klog.Infof("Created ConfigMap %s/%s with CA certificate", cm.namespace, cm.caConfigMap)

		return nil
	}

	existing.Data = configMap.Data
	existing.Labels = configMap.Labels

	_, err = cm.clientset.CoreV1().ConfigMaps(cm.namespace).Update(ctx, existing, metav1.UpdateOptions{})
	if err != nil {
		return fmt.Errorf("failed to update ConfigMap %s/%s: %w", cm.namespace, cm.caConfigMap, err)
	}

	klog.Infof("Updated ConfigMap %s/%s with CA certificate", cm.namespace, cm.caConfigMap)

	return nil
}

// dnsNames returns the DNS SAN entries for the serving certificate.
func (cm *CertManager) dnsNames() []string {
	return []string{
		fmt.Sprintf("%s.%s.svc", cm.serviceName, cm.namespace),
		fmt.Sprintf("%s.%s.svc.cluster.local", cm.serviceName, cm.namespace),
		fmt.Sprintf("%s.%s", cm.serviceName, cm.namespace),
		cm.serviceName,
	}
}

// currentServiceIPs looks up the ClusterIP(s) of the controller service,
// returning nil on lookup failure (which skips IP validation rather than
// triggering spurious rotations from transient API errors).
func (cm *CertManager) currentServiceIPs(ctx context.Context) []net.IP {
	ips, err := cm.serviceIPs(ctx)
	if err != nil {
		klog.V(2).Infof("Skipping IP SAN validation: %v", err)
		return nil
	}

	return ips
}

// serviceIPs looks up the ClusterIP(s) of the controller service and returns
// them as net.IP values for use as IP SANs in the serving certificate.
// It returns an error if the service cannot be looked up.
func (cm *CertManager) serviceIPs(ctx context.Context) ([]net.IP, error) {
	svc, err := cm.clientset.CoreV1().Services(cm.namespace).Get(ctx, cm.serviceName, metav1.GetOptions{})
	if err != nil {
		return nil, fmt.Errorf("could not look up service %s/%s: %w", cm.namespace, cm.serviceName, err)
	}

	// Headless services have ClusterIP "None" - no IP SANs needed.
	if svc.Spec.ClusterIP == "None" || svc.Spec.ClusterIP == "" {
		return nil, nil
	}

	var ips []net.IP
	if ip := net.ParseIP(svc.Spec.ClusterIP); ip != nil {
		ips = append(ips, ip)
	}

	for _, cipStr := range svc.Spec.ClusterIPs {
		if ip := net.ParseIP(cipStr); ip != nil {
			// Deduplicate against already-collected IPs.
			dup := false

			for _, existing := range ips {
				if existing.Equal(ip) {
					dup = true
					break
				}
			}

			if !dup {
				ips = append(ips, ip)
			}
		}
	}

	if cm.serviceIPsChanged(ips) && len(ips) > 0 {
		names := make([]string, len(ips))
		for i, ip := range ips {
			names[i] = ip.String()
		}

		klog.Infof("Including service ClusterIP(s) as IP SANs: %v", names)
	}

	return ips, nil
}

func (cm *CertManager) serviceIPsChanged(ips []net.IP) bool {
	current := make([]string, len(ips))
	for i, ip := range ips {
		current[i] = ip.String()
	}

	slices.Sort(current)

	cm.serviceIPsMu.Lock()
	defer cm.serviceIPsMu.Unlock()

	changed := !cm.serviceIPsObserved || !slices.Equal(cm.lastObservedServiceIPs, current)
	cm.lastObservedServiceIPs = current
	cm.serviceIPsObserved = true

	return changed
}

// validateCertificate checks that the certificate is not expired, not expiring
// within the rotation threshold, contains the expected DNS SANs, and contains
// the expected IP SANs. expectedIPs may be nil to skip IP validation (e.g.
// when the service lookup failed).
func (cm *CertManager) validateCertificate(cert *x509.Certificate, expectedIPs []net.IP) bool {
	now := time.Now()

	if now.After(cert.NotAfter) {
		klog.Infof("Certificate has expired (NotAfter: %s)", cert.NotAfter.Format(time.RFC3339))
		return false
	}

	if cert.NotAfter.Sub(now) < rotationThreshold {
		klog.Infof("Certificate expires within rotation threshold (NotAfter: %s, threshold: %s)",
			cert.NotAfter.Format(time.RFC3339), rotationThreshold)

		return false
	}

	expectedDNS := cm.dnsNames()

	certDNS := make(map[string]bool)
	for _, name := range cert.DNSNames {
		certDNS[name] = true
	}

	for _, expected := range expectedDNS {
		if !certDNS[expected] {
			klog.Infof("Certificate missing expected DNS SAN: %s", expected)
			return false
		}
	}

	// Validate IP SANs when expected IPs are known (non-nil).
	// A nil slice means the service lookup failed or wasn't attempted,
	// so we skip IP validation to avoid spurious rotations.
	if expectedIPs != nil {
		certIPs := make(map[string]bool)
		for _, ip := range cert.IPAddresses {
			certIPs[ip.String()] = true
		}

		for _, expected := range expectedIPs {
			if !certIPs[expected.String()] {
				klog.Infof("Certificate missing expected IP SAN: %s", expected.String())
				return false
			}
		}
	}

	return true
}

// parseCertPEM parses a PEM-encoded certificate.
func parseCertPEM(data []byte) (*x509.Certificate, error) {
	block, _ := pem.Decode(data)
	if block == nil {
		return nil, fmt.Errorf("no PEM block found")
	}

	return x509.ParseCertificate(block.Bytes)
}

// parseRSAKeyPEM parses a PEM-encoded RSA private key.
func parseRSAKeyPEM(data []byte) (*rsa.PrivateKey, error) {
	block, _ := pem.Decode(data)
	if block == nil {
		return nil, fmt.Errorf("no PEM block found")
	}

	return x509.ParsePKCS1PrivateKey(block.Bytes)
}

// randomSerialNumber generates a random serial number for x509 certificates.
func randomSerialNumber() (*big.Int, error) {
	serialNumberLimit := new(big.Int).Lsh(big.NewInt(1), 128)
	return rand.Int(rand.Reader, serialNumberLimit)
}
