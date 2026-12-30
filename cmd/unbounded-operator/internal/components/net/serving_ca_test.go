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
	"math/big"
	"testing"
	"time"

	admissionregistrationv1 "k8s.io/api/admissionregistration/v1"
	corev1 "k8s.io/api/core/v1"
	rbacv1 "k8s.io/api/rbac/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	apiregistrationv1 "k8s.io/kube-aggregator/pkg/apis/apiregistration/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
)

func servingCAEnv(t *testing.T, more ...client.Object) *component.Env {
	t.Helper()

	objects := []client.Object{
		&corev1.Service{
			ObjectMeta: metav1.ObjectMeta{Name: controllerName, Namespace: component.DefaultNamespace},
			Spec:       corev1.ServiceSpec{ClusterIP: "10.0.0.1"},
		},
		&rbacv1.Role{ObjectMeta: metav1.ObjectMeta{Name: controllerName, Namespace: component.DefaultNamespace}},
		&rbacv1.ClusterRole{ObjectMeta: metav1.ObjectMeta{Name: controllerName}},
	}

	return testEnv(t, append(objects, more...)...)
}

func servingSecret(t *testing.T, env *component.Env) *corev1.Secret {
	t.Helper()

	secret := &corev1.Secret{}
	if err := env.Client.Get(t.Context(), client.ObjectKey{Namespace: env.Namespace, Name: servingSecretName}, secret); err != nil {
		t.Fatal(err)
	}

	return secret
}

func servingCAMap(t *testing.T, env *component.Env) *corev1.ConfigMap {
	t.Helper()

	cm := &corev1.ConfigMap{}
	if err := env.Client.Get(t.Context(), client.ObjectKey{Namespace: env.Namespace, Name: servingCAName}, cm); err != nil {
		t.Fatal(err)
	}

	return cm
}

func TestOperatorBootstrapsServingCAWithServiceIPAndStableHMAC(t *testing.T) {
	env := servingCAEnv(t)
	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	secret := servingSecret(t, env)

	ca, err := parseServingCA(secret.Data["ca.crt"])
	if err != nil {
		t.Fatal(err)
	}

	if _, err := tls.X509KeyPair(secret.Data["tls.crt"], secret.Data["tls.key"]); err != nil {
		t.Fatal(err)
	}

	leaf, err := x509.ParseCertificate(pemBlock(t, secret.Data["tls.crt"]))
	if err != nil {
		t.Fatal(err)
	}

	pool := x509.NewCertPool()
	pool.AddCert(ca)

	if _, err := leaf.Verify(x509.VerifyOptions{Roots: pool, DNSName: "10.0.0.1"}); err != nil {
		t.Fatalf("serving certificate does not verify for allocated Service IP: %v", err)
	}

	if len(secret.Data["hmac.key"]) != minimumHMACKeySize || len(secret.Data["previous-node-ca.crt"]) != 0 {
		t.Fatal("bootstrap lost HMAC key or unexpectedly saved a previous CA")
	}

	if got := servingCAMap(t, env).Data[servingCAKey]; got != string(secret.Data["ca.crt"]) {
		t.Fatal("public ConfigMap does not match serving Secret")
	}
}

func pemBlock(t *testing.T, data []byte) []byte {
	t.Helper()

	block, _ := pem.Decode(data)
	if block == nil {
		t.Fatal("missing PEM block")
	}

	return block.Bytes
}

func TestOperatorRenewsCertificateWithoutChangingCAOrHMAC(t *testing.T) {
	env := servingCAEnv(t)
	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	secret := servingSecret(t, env)
	oldCA := bytes.Clone(secret.Data["ca.crt"])
	oldHMAC := bytes.Clone(secret.Data["hmac.key"])

	secret.Data["tls.crt"] = []byte("invalid")
	if err := env.Client.Update(t.Context(), secret); err != nil {
		t.Fatal(err)
	}

	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	renewed := servingSecret(t, env)
	if !bytes.Equal(renewed.Data["ca.crt"], oldCA) || !bytes.Equal(renewed.Data["hmac.key"], oldHMAC) {
		t.Fatal("serving certificate renewal changed the CA or HMAC key")
	}

	if _, err := tls.X509KeyPair(renewed.Data["tls.crt"], renewed.Data["tls.key"]); err != nil {
		t.Fatal(err)
	}
}

func TestOperatorBootstrapRetriesPublicCAWithoutReplacingSecret(t *testing.T) {
	env := servingCAEnv(t)
	failure := errors.New("ConfigMap unavailable")
	failOnce := true

	env.Client = interceptor.NewClient(env.Client.(client.WithWatch), interceptor.Funcs{
		Create: func(ctx context.Context, inner client.WithWatch, obj client.Object, opts ...client.CreateOption) error {
			if obj.GetName() == servingCAName && failOnce {
				failOnce = false
				return failure
			}

			return inner.Create(ctx, obj, opts...)
		},
	})
	if err := ensureServingCA(t.Context(), env); !errors.Is(err, failure) {
		t.Fatalf("bootstrap error = %v, want ConfigMap failure", err)
	}

	first := servingSecret(t, env)
	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	if got := servingSecret(t, env); !bytes.Equal(got.Data["ca.crt"], first.Data["ca.crt"]) ||
		!bytes.Equal(got.Data["hmac.key"], first.Data["hmac.key"]) {
		t.Fatal("retry replaced the bootstrap CA or HMAC")
	}

	if got := servingCAMap(t, env).Data[servingCAKey]; got != string(first.Data["ca.crt"]) {
		t.Fatal("retry did not publish the public CA")
	}
}

func TestOperatorSteadyStateDoesNotWrite(t *testing.T) {
	env := servingCAEnv(t)
	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	writes := 0

	env.Client = interceptor.NewClient(env.Client.(client.WithWatch), interceptor.Funcs{
		Create: func(ctx context.Context, inner client.WithWatch, obj client.Object, opts ...client.CreateOption) error {
			writes++
			return inner.Create(ctx, obj, opts...)
		},
		Update: func(ctx context.Context, inner client.WithWatch, obj client.Object, opts ...client.UpdateOption) error {
			writes++
			return inner.Update(ctx, obj, opts...)
		},
	})
	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	if writes != 0 {
		t.Fatalf("unchanged serving CA caused %d writes", writes)
	}
}

func TestOperatorRegistrationRejectsPublicCATampering(t *testing.T) {
	env := servingCAEnv(t)
	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	cm := servingCAMap(t, env)

	cm.Data[servingCAKey] = "untrusted"
	if err := env.Client.Update(t.Context(), cm); err != nil {
		t.Fatal(err)
	}

	desired := &unstructured.Unstructured{}
	desired.SetGroupVersionKind(registrations[2].gvk)
	desired.SetName(registrations[2].name)

	if err := applyRegistrationWithCurrentCA(t.Context(), env, desired); err == nil {
		t.Fatal("registration trusted a public ConfigMap that disagreed with the serving Secret")
	}
}

func expiringServingSecret(t *testing.T, env *component.Env) *corev1.Secret {
	t.Helper()

	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}

	now := time.Now()
	caTemplate := &x509.Certificate{
		SerialNumber: big.NewInt(1), Subject: pkix.Name{CommonName: "old-net-ca"},
		NotBefore: now.Add(-time.Hour), NotAfter: now.Add(180 * 24 * time.Hour),
		KeyUsage:              x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature,
		BasicConstraintsValid: true, IsCA: true,
	}

	der, err := x509.CreateCertificate(rand.Reader, caTemplate, caTemplate, &key.PublicKey, key)
	if err != nil {
		t.Fatal(err)
	}

	ca, err := x509.ParseCertificate(der)
	if err != nil {
		t.Fatal(err)
	}

	cert, certKey, err := issueControllerCertificate(t.Context(), env, ca, key)
	if err != nil {
		t.Fatal(err)
	}

	secret := &corev1.Secret{
		ObjectMeta: metav1.ObjectMeta{Name: servingSecretName, Namespace: env.Namespace},
		Data: map[string][]byte{
			"ca.crt":  pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}),
			"ca.key":  pem.EncodeToMemory(&pem.Block{Type: "RSA PRIVATE KEY", Bytes: x509.MarshalPKCS1PrivateKey(key)}),
			"tls.crt": cert, "tls.key": certKey, "hmac.key": bytes.Repeat([]byte{42}, minimumHMACKeySize),
		},
	}
	if err := env.Client.Create(t.Context(), secret); err != nil {
		t.Fatal(err)
	}

	return secret
}

func registrationsWithCA(ca []byte) []client.Object {
	return []client.Object{
		&admissionregistrationv1.ValidatingWebhookConfiguration{
			ObjectMeta: metav1.ObjectMeta{Name: registrations[0].name},
			Webhooks:   []admissionregistrationv1.ValidatingWebhook{{Name: "net", ClientConfig: admissionregistrationv1.WebhookClientConfig{CABundle: ca}}},
		},
		&admissionregistrationv1.MutatingWebhookConfiguration{
			ObjectMeta: metav1.ObjectMeta{Name: registrations[1].name},
			Webhooks:   []admissionregistrationv1.MutatingWebhook{{Name: "net", ClientConfig: admissionregistrationv1.WebhookClientConfig{CABundle: ca}}},
		},
		&apiregistrationv1.APIService{
			ObjectMeta: metav1.ObjectMeta{Name: registrations[2].name},
			Spec:       apiregistrationv1.APIServiceSpec{CABundle: ca},
		},
	}
}

func assertRegistrationTrust(t *testing.T, env *component.Env, ca []byte) {
	t.Helper()

	for _, registration := range registrations {
		object := &unstructured.Unstructured{}
		object.SetGroupVersionKind(registration.gvk)

		if err := env.Client.Get(t.Context(), client.ObjectKey{Name: registration.name}, object); err != nil {
			t.Fatal(err)
		}

		if !hasCABundle(object, ca) {
			t.Fatalf("%s lost expected serving trust", registration.name)
		}
	}
}

func TestOperatorRotationPrepublishesAndRecoversAfterInterleaving(t *testing.T) {
	env := servingCAEnv(t)

	old := expiringServingSecret(t, env)
	for _, registration := range registrationsWithCA(old.Data["ca.crt"]) {
		if err := env.Client.Create(t.Context(), registration); err != nil {
			t.Fatal(err)
		}
	}

	if err := publishServingCA(t.Context(), env, old.Data["ca.crt"]); err != nil {
		t.Fatal(err)
	}
	// A stale plan has already captured the old trust value. Its execution
	// must reload the bundle after the rotation operation runs.
	stale := &unstructured.Unstructured{}
	stale.SetGroupVersionKind(registrations[2].gvk)

	if err := env.Client.Get(t.Context(), client.ObjectKey{Name: registrations[2].name}, stale); err != nil {
		t.Fatal(err)
	}

	stale.SetResourceVersion("")

	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	current := servingSecret(t, env)
	if bytes.Equal(old.Data["ca.crt"], current.Data["ca.crt"]) ||
		!bytes.Equal(old.Data["hmac.key"], current.Data["hmac.key"]) ||
		!bytes.Equal(old.Data["ca.crt"], current.Data["previous-node-ca.crt"]) {
		t.Fatal("CA rotation did not preserve HMAC and bounded previous public CA")
	}

	bundle := append(bytes.Clone(current.Data["ca.crt"]), old.Data["ca.crt"]...)
	if got := servingCAMap(t, env).Data[servingCAKey]; got != string(bundle) {
		t.Fatal("node trust was not prepublished")
	}

	assertRegistrationTrust(t, env, bundle)

	if err := applyRegistrationWithCurrentCA(t.Context(), env, stale); err != nil {
		t.Fatal(err)
	}

	assertRegistrationTrust(t, env, bundle)

	// Expiry removes old trust, including on a fresh operator process.
	current.Data["previous-node-ca-until"] = []byte(time.Now().Add(-time.Minute).Format(time.RFC3339Nano))
	if err := env.Client.Update(t.Context(), current); err != nil {
		t.Fatal(err)
	}

	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	current = servingSecret(t, env)
	if got := servingCAMap(t, env).Data[servingCAKey]; got != string(current.Data["ca.crt"]) {
		t.Fatal("expired previous trust retained in node ConfigMap")
	}

	assertRegistrationTrust(t, env, current.Data["ca.crt"])
}

func TestOperatorRotationFailureLeavesOldServingSecretAndRetries(t *testing.T) {
	env := servingCAEnv(t)

	old := expiringServingSecret(t, env)
	for _, registration := range registrationsWithCA(old.Data["ca.crt"]) {
		if err := env.Client.Create(t.Context(), registration); err != nil {
			t.Fatal(err)
		}
	}

	failure := errors.New("registration update rejected")
	failOnce := true

	env.Client = interceptor.NewClient(env.Client.(client.WithWatch), interceptor.Funcs{
		Update: func(ctx context.Context, inner client.WithWatch, obj client.Object, opts ...client.UpdateOption) error {
			if obj.GetName() == registrations[2].name && failOnce {
				failOnce = false
				return failure
			}

			return inner.Update(ctx, obj, opts...)
		},
	})
	if err := ensureServingCA(t.Context(), env); !errors.Is(err, failure) {
		t.Fatalf("rotation error = %v, want registration failure", err)
	}

	if got := servingSecret(t, env); !bytes.Equal(got.Data["ca.crt"], old.Data["ca.crt"]) {
		t.Fatal("Secret switched before every registration trusted the candidate CA")
	}

	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	if got := servingSecret(t, env); bytes.Equal(got.Data["ca.crt"], old.Data["ca.crt"]) {
		t.Fatal("retry did not complete rotation")
	}
}

func TestOperatorMigrationAndRollbackGate(t *testing.T) {
	env := servingCAEnv(t)
	secret := expiringServingSecret(t, env)
	oldPod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{
			Namespace: env.Namespace, Name: "old-controller",
			Labels: map[string]string{"app.kubernetes.io/name": controllerName},
		},
		Spec: corev1.PodSpec{Containers: []corev1.Container{{Name: "controller"}}},
	}

	oldOperator := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{
			Namespace: env.Namespace, Name: "old-operator",
			Labels: map[string]string{"app.kubernetes.io/name": "unbounded-operator"},
		},
		Spec: corev1.PodSpec{Containers: []corev1.Container{{Name: "controller"}}},
	}
	for _, pod := range []*corev1.Pod{oldPod, oldOperator} {
		if err := env.Client.Create(t.Context(), pod); err != nil {
			t.Fatal(err)
		}
	}

	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	if !bytes.Equal(servingSecret(t, env).Data["ca.crt"], secret.Data["ca.crt"]) {
		t.Fatal("operator rotated while old binaries could write")
	}

	if err := env.Client.Delete(t.Context(), oldOperator); err != nil {
		t.Fatal(err)
	}

	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	if !bytes.Equal(servingSecret(t, env).Data["ca.crt"], secret.Data["ca.crt"]) {
		t.Fatal("operator rotated while old controller pod ran")
	}

	if err := env.Client.Delete(t.Context(), oldPod); err != nil {
		t.Fatal(err)
	}
	// The desired Deployment only contains the new, read-only binary. No
	// legacy Pod remains, so takeover is permitted after old RBAC is gone.
	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	rotated := servingSecret(t, env)
	if bytes.Equal(rotated.Data["ca.crt"], secret.Data["ca.crt"]) {
		t.Fatal("operator did not take over after old writers left")
	}

	owned, active, err := servingCAOwnership(t.Context(), env)
	if err != nil || !owned || !active {
		t.Fatal("operator ownership or CA overlap missing during rollback window")
	}

	oldPod.SetResourceVersion("")
	oldPod.SetUID("")

	if err := env.Client.Create(t.Context(), oldPod); err != nil {
		t.Fatal(err)
	}

	plan, _, err := (Component{}).Plan(t.Context(), env, site())
	if err != nil {
		t.Fatal(err)
	}

	for _, op := range plan.Operations {
		if op.Object.GetKind() != "Role" || op.Object.GetName() != controllerName ||
			op.Object.GetNamespace() != env.Namespace {
			continue
		}

		var role rbacv1.Role
		if err := runtime.DefaultUnstructuredConverter.FromUnstructured(op.Object.Object, &role); err != nil {
			t.Fatal(err)
		}

		if roleCanWriteServingCA(role.Rules) {
			t.Fatalf("rollback granted old controller CA write access during overlap: %+v", role.Rules)
		}

		return
	}

	t.Fatal("controller Role missing from rollback plan")
}

func TestOperatorDoesNotRenewWithoutReadOnlyRBAC(t *testing.T) {
	env := servingCAEnv(t)
	secret := expiringServingSecret(t, env)

	role := &rbacv1.Role{}
	if err := env.Client.Get(t.Context(), client.ObjectKey{Namespace: env.Namespace, Name: controllerName}, role); err != nil {
		t.Fatal(err)
	}

	role.Rules = []rbacv1.PolicyRule{{APIGroups: []string{""}, Resources: []string{"secrets"}, Verbs: []string{"update"}}}
	if err := env.Client.Update(t.Context(), role); err != nil {
		t.Fatal(err)
	}

	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	if !bytes.Equal(servingSecret(t, env).Data["ca.crt"], secret.Data["ca.crt"]) {
		t.Fatal("rotated while controller retained Secret write permission")
	}
}

func TestOperatorRetainsOldControllerGrantsUntilOwnershipHandoff(t *testing.T) {
	env := servingCAEnv(t, &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{
			Namespace: component.DefaultNamespace, Name: "legacy-net",
			Labels: map[string]string{"app.kubernetes.io/name": controllerName},
		},
		Spec: corev1.PodSpec{Containers: []corev1.Container{{Name: "controller"}}},
	})

	plan, _, err := (Component{}).Plan(t.Context(), env, site())
	if err != nil {
		t.Fatal(err)
	}

	for _, op := range plan.Operations {
		if op.Object.GetKind() != "Role" || op.Object.GetName() != controllerName ||
			op.Object.GetNamespace() != env.Namespace {
			continue
		}

		var role rbacv1.Role
		if err := runtime.DefaultUnstructuredConverter.FromUnstructured(op.Object.Object, &role); err != nil {
			t.Fatal(err)
		}

		if !roleCanWriteServingCA(role.Rules) {
			t.Fatal("old controller lost CA write permissions before replacement")
		}

		return
	}

	t.Fatal("controller Role missing from upgrade plan")
}

func TestOperatorLeavesMissingRegistrationsToReadinessGate(t *testing.T) {
	env := servingCAEnv(t)
	expiringServingSecret(t, env)

	if err := ensureServingCA(t.Context(), env); err != nil {
		t.Fatal(err)
	}

	if err := env.Client.Get(t.Context(), client.ObjectKey{Name: registrations[0].name},
		&admissionregistrationv1.ValidatingWebhookConfiguration{}); !apierrors.IsNotFound(err) {
		t.Fatalf("operator registered absent webhook before backend was serving: %v", err)
	}
}
