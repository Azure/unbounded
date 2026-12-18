// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package net

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/rsa"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"errors"
	"fmt"
	"math/big"
	"net"
	"slices"
	"time"

	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	rbacv1 "k8s.io/api/rbac/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"sigs.k8s.io/controller-runtime/pkg/client"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
)

const (
	servingSecretName    = "unbounded-net-serving-cert"
	servingCAValidity    = 10 * 365 * 24 * time.Hour
	servingCertValidity  = 365 * 24 * time.Hour
	servingCAThreshold   = 365 * 24 * time.Hour
	servingCertThreshold = 30 * 24 * time.Hour
	servingCAOverlap     = 2 * time.Hour
	servingCAPoll        = 5 * time.Minute
	minimumHMACKeySize   = 32
	servingCAOwnerKey    = "ca-owner"
	servingCAOwner       = "unbounded-operator"
	readOnlyCAFlag       = "--operator-owned-ca=true"
	operatorCAFlag       = "--operator-owned-net-ca=true"
)

func planServingCA(env *component.Env) component.Operation {
	obj := &unstructured.Unstructured{}
	obj.SetAPIVersion("v1")
	obj.SetKind("Secret")
	obj.SetNamespace(env.Namespace)
	obj.SetName(servingSecretName)

	return component.Operation{
		Kind: component.OpRun, Object: obj, Component: "net",
		DependsOn: []component.ObjectRef{{
			GVK:       schema.GroupVersionKind{Version: "v1", Kind: "Service"},
			Namespace: env.Namespace, Name: controllerName,
		}},
		Run: func(ctx context.Context) error { return ensureServingCA(ctx, env) },
	}
}

func legacyOperatorMayWrite(ctx context.Context, env *component.Env) (bool, error) {
	pods := &corev1.PodList{}
	if err := env.LiveReader().List(ctx, pods, client.InNamespace(env.Namespace),
		client.MatchingLabels{"app.kubernetes.io/name": "unbounded-operator"}); err != nil {
		return true, fmt.Errorf("list operator Pods: %w", err)
	}

	for i := range pods.Items {
		if !containerHasFlag(pods.Items[i].Spec.Containers, operatorCAFlag) {
			return true, nil
		}
	}

	return false, nil
}

// ensureServingCA runs in the leader-only component executor. No old controller
// may still hold write access when a serving certificate or CA is replaced.
func ensureServingCA(ctx context.Context, env *component.Env) error {
	oldOperator, err := legacyOperatorMayWrite(ctx, env)
	if err != nil {
		return err
	}

	if oldOperator {
		return nil
	}

	key := client.ObjectKey{Namespace: env.Namespace, Name: servingSecretName}
	secret := &corev1.Secret{}

	err = env.LiveReader().Get(ctx, key, secret)
	if apierrors.IsNotFound(err) {
		// Bootstrap a fresh installation before the controller pod starts.
		// Create is atomic: an old controller racing this operation either wins
		// or reads the same Secret; neither can overwrite an existing CA here.
		return bootstrapServingCA(ctx, env)
	}

	if err != nil {
		return fmt.Errorf("read serving Secret: %w", err)
	}

	legacy, err := legacyControllerMayWrite(ctx, env)
	if err != nil {
		return err
	}

	if legacy && string(secret.Data[servingCAOwnerKey]) != servingCAOwner {
		return nil
	}

	if err := verifyServingReadOnlyRBAC(ctx, env); err != nil {
		if errors.Is(err, errLegacyCAWrites) {
			// RBAC will converge later in this same pass. Do not compete with
			// the last old controller while it can still write.
			return nil
		}

		return err
	}

	currentCA, err := parseServingCA(secret.Data["ca.crt"])
	if err != nil {
		return fmt.Errorf("invalid existing serving CA; refusing unsafe rotation: %w", err)
	}

	currentKey, err := parseServingKey(secret.Data["ca.key"])
	if err != nil {
		return fmt.Errorf("invalid existing CA key: %w", err)
	}

	publicKey, ok := currentCA.PublicKey.(*rsa.PublicKey)
	if !ok || currentKey.E != publicKey.E || currentKey.N.Cmp(publicKey.N) != 0 {
		return fmt.Errorf("serving CA key does not match its certificate")
	}

	if string(secret.Data[servingCAOwnerKey]) != servingCAOwner {
		claimed := secret.DeepCopy()

		claimed.Data[servingCAOwnerKey] = []byte(servingCAOwner)
		if err := env.Client.Update(ctx, claimed); err != nil {
			return fmt.Errorf("claim serving CA ownership: %w", err)
		}

		secret = claimed
	}

	hmacKey := secret.Data["hmac.key"]
	if len(hmacKey) < minimumHMACKeySize {
		hmacKey = make([]byte, minimumHMACKeySize)
		if _, err := rand.Read(hmacKey); err != nil {
			return fmt.Errorf("generate HMAC key: %w", err)
		}
	}

	// A rotated CA remains trusted for node certificates during the bounded
	// overlap. An interrupted pass can always reconstruct this bundle from
	// the committed Secret, without depending on an in-memory transition.
	previous := validPreviousCA(secret)

	bundle := bytes.Clone(secret.Data["ca.crt"])
	if len(previous) != 0 {
		bundle = append(bundle, previous...)
	}

	if time.Until(currentCA.NotAfter) <= servingCAThreshold {
		return rotateServingCA(ctx, env, secret, hmacKey)
	}

	leaf, keyErr := tls.X509KeyPair(secret.Data["tls.crt"], secret.Data["tls.key"])

	valid := keyErr == nil && len(leaf.Certificate) != 0
	if valid {
		cert, parseErr := x509.ParseCertificate(leaf.Certificate[0])
		roots := x509.NewCertPool()
		roots.AddCert(currentCA)

		if parseErr == nil {
			_, parseErr = cert.Verify(x509.VerifyOptions{
				Roots: roots, DNSName: controllerDNS(env.Namespace),
				KeyUsages: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
			})
		}

		valid = parseErr == nil && time.Until(cert.NotAfter) > servingCertThreshold
		if valid {
			valid, err = servingCertMatchesService(ctx, env, cert)
			if err != nil {
				return err
			}
		}
	}

	if !valid || len(secret.Data["hmac.key"]) < minimumHMACKeySize {
		certPEM, keyPEM, issueErr := issueControllerCertificate(ctx, env, currentCA, currentKey)
		if issueErr != nil {
			return issueErr
		}

		updated := secret.DeepCopy()
		updated.Data["tls.crt"], updated.Data["tls.key"] = certPEM, keyPEM

		updated.Data["hmac.key"] = hmacKey
		if err := env.Client.Update(ctx, updated); err != nil {
			return fmt.Errorf("renew serving certificate: %w", err)
		}
	}

	if err := publishServingCA(ctx, env, bundle); err != nil {
		return err
	}

	// The registration gate may withhold writes while the backend is down.
	// Do not remove previous trust until its overlap has elapsed.
	if len(previous) == 0 {
		return synchronizeRegistrationCAs(ctx, env, bundle)
	}

	return nil
}

func bootstrapServingCA(ctx context.Context, env *component.Env) error {
	legacy, err := legacyControllerMayWrite(ctx, env)
	if err != nil {
		return err
	}

	if legacy {
		// An existing old controller is responsible for its missing Secret.
		return nil
	}

	if err := verifyServingReadOnlyRBAC(ctx, env); err != nil {
		// On a fresh install neither the Role nor Deployment exists yet;
		// the operator must provision the Secret before starting the pod.
		deployment := &appsv1.Deployment{}

		deployErr := env.LiveReader().Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: controllerName}, deployment)
		if !apierrors.IsNotFound(deployErr) || !apierrors.IsNotFound(err) {
			return err
		}
	}

	ca, caKey, caPEM, keyPEM, err := issueServingCA()
	if err != nil {
		return err
	}

	certPEM, certKey, err := issueControllerCertificate(ctx, env, ca, caKey)
	if err != nil {
		return err
	}

	hmacKey := make([]byte, minimumHMACKeySize)
	if _, err := rand.Read(hmacKey); err != nil {
		return fmt.Errorf("generate HMAC key: %w", err)
	}

	secret := &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Name: servingSecretName, Namespace: env.Namespace},
		Type:       corev1.SecretTypeTLS,
		Data: map[string][]byte{
			"ca.crt": caPEM, "ca.key": keyPEM,
			"tls.crt": certPEM, "tls.key": certKey, "hmac.key": hmacKey,
			servingCAOwnerKey: []byte(servingCAOwner),
		},
	}
	if err := env.Client.Create(ctx, secret); err != nil {
		return fmt.Errorf("create serving Secret: %w", err)
	}

	return publishServingCA(ctx, env, caPEM)
}

func rotateServingCA(ctx context.Context, env *component.Env, existing *corev1.Secret, hmacKey []byte) error {
	newCA, newKey, newPEM, newKeyPEM, err := issueServingCA()
	if err != nil {
		return err
	}

	certPEM, certKey, err := issueControllerCertificate(ctx, env, newCA, newKey)
	if err != nil {
		return err
	}

	// Both roots must reach all existing registrations AND the node ConfigMap
	// before the new server certificate can be served. All writes are retried
	// on the next pass; a failure here leaves the old Secret and its valid root.
	oldPEM := existing.Data["ca.crt"]

	dual := append(bytes.Clone(newPEM), oldPEM...)
	if err := synchronizeRegistrationCAs(ctx, env, dual); err != nil {
		return fmt.Errorf("prepublish registration trust: %w", err)
	}

	if err := publishServingCA(ctx, env, dual); err != nil {
		return fmt.Errorf("prepublish node trust: %w", err)
	}

	until := time.Now().Add(servingCAOverlap)

	old, err := parseServingCA(oldPEM)
	if err != nil {
		return fmt.Errorf("parse previous serving CA: %w", err)
	}

	if old.NotAfter.Before(until) {
		until = old.NotAfter
	}

	updated := existing.DeepCopy()
	updated.Data["ca.crt"], updated.Data["ca.key"] = newPEM, newKeyPEM
	updated.Data["tls.crt"], updated.Data["tls.key"] = certPEM, certKey
	updated.Data["hmac.key"] = hmacKey
	updated.Data["previous-node-ca.crt"] = bytes.Clone(oldPEM)

	updated.Data["previous-node-ca-until"] = []byte(until.Format(time.RFC3339Nano))
	if err := env.Client.Update(ctx, updated); err != nil {
		return fmt.Errorf("switch serving CA Secret: %w", err)
	}

	return nil
}

func validPreviousCA(secret *corev1.Secret) []byte {
	until, err := time.Parse(time.RFC3339Nano, string(secret.Data["previous-node-ca-until"]))
	if err != nil || !time.Now().Before(until) {
		return nil
	}

	ca, err := parseServingCA(secret.Data["previous-node-ca.crt"])
	if err != nil || !time.Now().Before(ca.NotAfter) {
		return nil
	}

	return secret.Data["previous-node-ca.crt"]
}

func parseServingCA(data []byte) (*x509.Certificate, error) {
	block, rest := pem.Decode(data)
	if block == nil || block.Type != "CERTIFICATE" || len(bytes.TrimSpace(rest)) != 0 {
		return nil, fmt.Errorf("invalid CA PEM")
	}

	ca, err := x509.ParseCertificate(block.Bytes)
	if err != nil || !ca.IsCA || time.Until(ca.NotAfter) <= 0 {
		return nil, fmt.Errorf("invalid or expired CA certificate: %v", err)
	}

	return ca, nil
}

func parseServingKey(data []byte) (*rsa.PrivateKey, error) {
	block, _ := pem.Decode(data)
	if block == nil {
		return nil, fmt.Errorf("invalid CA key PEM")
	}

	return x509.ParsePKCS1PrivateKey(block.Bytes)
}

func issueServingCA() (*x509.Certificate, *rsa.PrivateKey, []byte, []byte, error) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		return nil, nil, nil, nil, err
	}

	serial, err := rand.Int(rand.Reader, new(big.Int).Lsh(big.NewInt(1), 128))
	if err != nil {
		return nil, nil, nil, nil, err
	}

	now := time.Now()
	template := &x509.Certificate{
		SerialNumber: serial, Subject: pkix.Name{CommonName: "unbounded-net-ca"},
		NotBefore: now.Add(-time.Hour), NotAfter: now.Add(servingCAValidity),
		KeyUsage:              x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature,
		BasicConstraintsValid: true, IsCA: true, MaxPathLenZero: true,
	}

	der, err := x509.CreateCertificate(rand.Reader, template, template, &key.PublicKey, key)
	if err != nil {
		return nil, nil, nil, nil, err
	}

	ca, err := x509.ParseCertificate(der)
	if err != nil {
		return nil, nil, nil, nil, err
	}

	return ca, key, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}),
		pem.EncodeToMemory(&pem.Block{Type: "RSA PRIVATE KEY", Bytes: x509.MarshalPKCS1PrivateKey(key)}), nil
}

func controllerDNS(namespace string) string { return controllerName + "." + namespace + ".svc" }

func servingCertMatchesService(ctx context.Context, env *component.Env, cert *x509.Certificate) (bool, error) {
	service := &corev1.Service{}
	if err := env.LiveReader().Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: controllerName}, service); err != nil {
		return false, fmt.Errorf("read controller Service: %w", err)
	}

	for _, address := range append([]string{service.Spec.ClusterIP}, service.Spec.ClusterIPs...) {
		if ip := net.ParseIP(address); ip != nil && cert.VerifyHostname(ip.String()) != nil {
			return false, nil
		}
	}

	return true, nil
}

func issueControllerCertificate(ctx context.Context, env *component.Env, ca *x509.Certificate, caKey *rsa.PrivateKey) ([]byte, []byte, error) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		return nil, nil, err
	}

	serial, err := rand.Int(rand.Reader, new(big.Int).Lsh(big.NewInt(1), 128))
	if err != nil {
		return nil, nil, err
	}

	now := time.Now()
	dns := controllerDNS(env.Namespace)
	cert := &x509.Certificate{
		SerialNumber: serial, Subject: pkix.Name{CommonName: dns},
		DNSNames:  []string{dns, dns + ".cluster.local", controllerName + "." + env.Namespace, controllerName},
		NotBefore: now.Add(-time.Hour), NotAfter: now.Add(servingCertValidity),
		KeyUsage:              x509.KeyUsageDigitalSignature | x509.KeyUsageKeyEncipherment,
		ExtKeyUsage:           []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		BasicConstraintsValid: true,
	}

	service := &corev1.Service{}
	if err := env.LiveReader().Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: controllerName}, service); err == nil {
		for _, address := range append([]string{service.Spec.ClusterIP}, service.Spec.ClusterIPs...) {
			if ip := net.ParseIP(address); ip != nil {
				present := false
				for _, known := range cert.IPAddresses {
					present = present || known.Equal(ip)
				}

				if !present {
					cert.IPAddresses = append(cert.IPAddresses, ip)
				}
			}
		}
	} else {
		return nil, nil, fmt.Errorf("read controller Service: %w", err)
	}

	der, err := x509.CreateCertificate(rand.Reader, cert, ca, &key.PublicKey, caKey)
	if err != nil {
		return nil, nil, err
	}

	return pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}),
		pem.EncodeToMemory(&pem.Block{Type: "RSA PRIVATE KEY", Bytes: x509.MarshalPKCS1PrivateKey(key)}), nil
}

func publishServingCA(ctx context.Context, env *component.Env, bundle []byte) error {
	key := client.ObjectKey{Namespace: env.Namespace, Name: servingCAName}
	cm := &corev1.ConfigMap{}

	err := env.LiveReader().Get(ctx, key, cm)
	if apierrors.IsNotFound(err) {
		return env.Client.Create(ctx, &corev1.ConfigMap{
			ObjectMeta: metav1.ObjectMeta{Name: servingCAName, Namespace: env.Namespace},
			Data:       map[string]string{servingCAKey: string(bundle)},
		})
	}

	if err != nil {
		return fmt.Errorf("read serving CA ConfigMap: %w", err)
	}

	if cm.Data[servingCAKey] == string(bundle) {
		return nil
	}

	if cm.Data == nil {
		cm.Data = make(map[string]string)
	}

	cm.Data[servingCAKey] = string(bundle)

	return env.Client.Update(ctx, cm)
}

func synchronizeRegistrationCAs(ctx context.Context, env *component.Env, bundle []byte) error {
	for _, registration := range registrations {
		live := &unstructured.Unstructured{}
		live.SetGroupVersionKind(registration.gvk)

		err := env.LiveReader().Get(ctx, client.ObjectKey{Name: registration.name}, live)
		if apierrors.IsNotFound(err) {
			continue
		}

		if err != nil {
			return fmt.Errorf("read registration %s: %w", registration.name, err)
		}

		if hasCABundle(live, bundle) {
			continue
		}

		if err := stampCABundle(live, bundle); err != nil {
			return err
		}

		if err := env.Client.Update(ctx, live); err != nil {
			return fmt.Errorf("update registration %s: %w", registration.name, err)
		}
	}

	return nil
}

// legacyControllerMayWrite recognizes a rolled-out consumer from a flag that
// older controller binaries do not accept. A running old pod, including a
// terminating pod, keeps legacy grants intact and blocks operator rotation.
func legacyControllerMayWrite(ctx context.Context, env *component.Env) (bool, error) {
	deployment := &appsv1.Deployment{}

	err := env.LiveReader().Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: controllerName}, deployment)
	if err != nil && !apierrors.IsNotFound(err) {
		return true, fmt.Errorf("read controller Deployment: %w", err)
	}

	deployed := err == nil

	pods := &corev1.PodList{}
	if err := env.LiveReader().List(ctx, pods, client.InNamespace(env.Namespace),
		client.MatchingLabels{"app.kubernetes.io/name": controllerName}); err != nil {
		return true, fmt.Errorf("list controller Pods: %w", err)
	}

	for i := range pods.Items {
		pod := &pods.Items[i]
		if !containerHasReadOnlyFlag(pod.Spec.Containers) {
			return true, nil
		}
	}

	if !deployed {
		return len(pods.Items) > 0, nil
	}

	return !containerHasReadOnlyFlag(deployment.Spec.Template.Spec.Containers), nil
}

func servingCAOwnership(ctx context.Context, env *component.Env) (bool, bool, error) {
	secret := &corev1.Secret{}

	err := env.LiveReader().Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: servingSecretName}, secret)
	if apierrors.IsNotFound(err) {
		return false, false, nil
	}

	if err != nil {
		return false, false, fmt.Errorf("read serving Secret ownership: %w", err)
	}

	return string(secret.Data[servingCAOwnerKey]) == servingCAOwner, len(validPreviousCA(secret)) != 0, nil
}

func containerHasReadOnlyFlag(containers []corev1.Container) bool {
	return containerHasFlag(containers, readOnlyCAFlag)
}

func containerHasFlag(containers []corev1.Container, flag string) bool {
	for _, container := range containers {
		if container.Name == "controller" {
			return slices.Contains(container.Args, flag)
		}
	}

	return false
}

func verifyServingReadOnlyRBAC(ctx context.Context, env *component.Env) error {
	role := &rbacv1.Role{}
	if err := env.LiveReader().Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: controllerName}, role); err != nil {
		return fmt.Errorf("read controller Role: %w", err)
	}

	cluster := &rbacv1.ClusterRole{}
	if err := env.LiveReader().Get(ctx, client.ObjectKey{Name: controllerName}, cluster); err != nil {
		return fmt.Errorf("read controller ClusterRole: %w", err)
	}

	if roleCanWriteServingCA(role.Rules) || roleCanWriteServingCA(cluster.Rules) {
		return errLegacyCAWrites
	}

	return nil
}

var errLegacyCAWrites = errors.New("old controller retains CA write permissions")

func roleCanWriteServingCA(rules []rbacv1.PolicyRule) bool {
	for _, rule := range rules {
		writes := slices.Contains(rule.Verbs, "*") || slices.Contains(rule.Verbs, "create") ||
			slices.Contains(rule.Verbs, "update") || slices.Contains(rule.Verbs, "patch")
		if !writes {
			continue
		}

		for _, resource := range []string{"secrets", "configmaps", "validatingwebhookconfigurations", "mutatingwebhookconfigurations", "apiservices", "*"} {
			if slices.Contains(rule.Resources, resource) {
				return true
			}
		}
	}

	return false
}

func appendLegacyCARules(obj *unstructured.Unstructured) error {
	rules, _, err := unstructured.NestedSlice(obj.Object, "rules")
	if err != nil {
		return err
	}

	legacy := []struct{ group, resource, name string }{
		{"", "secrets", servingSecretName},
		{"", "configmaps", servingCAName},
	}
	if obj.GetKind() == "ClusterRole" {
		legacy = []struct{ group, resource, name string }{
			{"admissionregistration.k8s.io", "validatingwebhookconfigurations", "unbounded-net-validating-webhook"},
			{"admissionregistration.k8s.io", "mutatingwebhookconfigurations", "unbounded-net-mutating-webhook"},
			{"apiregistration.k8s.io", "apiservices", "v1alpha1.status.net.unbounded-cloud.io"},
		}
	} else {
		for _, resource := range []string{"secrets", "configmaps"} {
			rules = append(rules, map[string]any{"apiGroups": []any{""}, "resources": []any{resource}, "verbs": []any{"create"}})
		}
	}

	for _, entry := range legacy {
		rules = append(rules, map[string]any{
			"apiGroups": []any{entry.group}, "resources": []any{entry.resource},
			"resourceNames": []any{entry.name}, "verbs": []any{"get", "update", "patch"},
		})
	}

	return unstructured.SetNestedSlice(obj.Object, rules, "rules")
}

func applyRegistrationWithCurrentCA(ctx context.Context, env *component.Env, obj *unstructured.Unstructured) error {
	secret := &corev1.Secret{}
	if err := env.LiveReader().Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: servingSecretName}, secret); err != nil {
		return fmt.Errorf("read authoritative serving CA: %w", err)
	}

	if _, err := parseServingCA(secret.Data["ca.crt"]); err != nil {
		return err
	}

	ca := bytes.Clone(secret.Data["ca.crt"])
	if previous := validPreviousCA(secret); len(previous) > 0 {
		ca = append(ca, previous...)
	}

	cm := &corev1.ConfigMap{}
	if err := env.LiveReader().Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: servingCAName}, cm); err != nil {
		return fmt.Errorf("read current serving CA: %w", err)
	}

	if cm.Data[servingCAKey] != string(ca) {
		return fmt.Errorf("serving CA publication is not synchronized with the Secret")
	}

	desired := obj.DeepCopy()
	if err := stampCABundle(desired, ca); err != nil {
		return err
	}

	return env.ApplyObject(ctx, desired)
}
