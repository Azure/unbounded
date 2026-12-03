// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package redfish

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	"k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
)

func TestObserveCertificate(t *testing.T) {
	var httpRequests atomic.Int64

	srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		httpRequests.Add(1)
		http.Error(w, "observation must not send an HTTP request", http.StatusBadRequest)
	}))
	t.Cleanup(srv.Close)

	fingerprint, err := ObserveCertificate(t.Context(), srv.URL+"/redfish/v1")
	require.NoError(t, err)
	require.Equal(t, v1alpha3.SHA256Fingerprint(srv.Certificate().Raw), fingerprint)
	require.Zero(t, httpRequests.Load(), "observation must only perform a TLS handshake")
}

func TestObserveCertificateRequiresHTTPS(t *testing.T) {
	_, err := ObserveCertificate(t.Context(), "http://127.0.0.1:8080/redfish/v1")
	require.ErrorContains(t, err, "must use https")
}

func TestRedfishReconcilerObservesCertificateWithoutCredentials(t *testing.T) {
	var httpRequests atomic.Int64

	srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		httpRequests.Add(1)
		http.Error(w, "observation must not send an HTTP request", http.StatusBadRequest)
	}))
	t.Cleanup(srv.Close)

	machine := testMachine("node-observe", srv.URL)
	// Deliberately omit the password Secret. Observation must not need it.
	reconciler := newTestReconciler(t, machine)

	result, updated := reconcileMachine(t, reconciler, machine.Name)
	require.Equal(t, time.Minute, result.RequeueAfter)

	rf := updated.Spec.Netboot().Redfish
	require.Empty(t, rf.CertFingerprint, "observation must not trust the certificate")
	require.NotNil(t, updated.Status.Redfish)
	require.Equal(t, tlsServerFingerprint(srv), updated.Status.Redfish.ObservedCertFingerprint)
	require.NotNil(t, updated.Status.Redfish.ObservedAt)

	condition := requireRedfishCondition(t, updated, metav1.ConditionFalse, ReasonCertificateNotTrusted)
	require.Contains(t, condition.Message, tlsServerFingerprint(srv))
	require.Zero(t, httpRequests.Load(), "observation must not send credentials in an HTTP request")
}

func TestRedfishReconcilerMigratesLegacyTrust(t *testing.T) {
	legacyFingerprint := strings.Repeat("ab:", 31) + "ab"
	legacyEK := "-----BEGIN PUBLIC KEY-----\nlegacy\n-----END PUBLIC KEY-----"

	machine := testMachine("node-migrate", "https://bmc.example.test")
	machine.Status.Redfish = &v1alpha3.RedfishStatus{
		CertFingerprint:         legacyFingerprint,
		ObservedCertFingerprint: "observed-fingerprint",
	}
	machine.Status.TPM = &v1alpha3.TPMStatus{
		EKPublicKey:         legacyEK,
		ObservedEKPublicKey: "observed-ek",
	}

	reconciler := newTestReconciler(t, machine)

	result, updated := reconcileMachine(t, reconciler, machine.Name)
	require.Positive(t, result.RequeueAfter)
	require.Equal(t, legacyFingerprint, updated.Spec.Netboot().Redfish.CertFingerprint)
	require.NotNil(t, updated.Spec.Netboot().TPM)
	require.Equal(t, legacyEK, updated.Spec.Netboot().TPM.EKPublicKey)

	result, updated = reconcileMachine(t, reconciler, machine.Name)
	require.Positive(t, result.RequeueAfter)
	require.NotNil(t, updated.Status.Redfish)
	require.Empty(t, updated.Status.Redfish.CertFingerprint)
	require.Equal(t, "observed-fingerprint", updated.Status.Redfish.ObservedCertFingerprint)
	require.NotNil(t, updated.Status.TPM)
	require.Empty(t, updated.Status.TPM.EKPublicKey)
	require.Equal(t, "observed-ek", updated.Status.TPM.ObservedEKPublicKey)
}

func TestRedfishReconcilerMigratesTPMWithoutRedfish(t *testing.T) {
	legacyEK := "-----BEGIN PUBLIC KEY-----\nlegacy\n-----END PUBLIC KEY-----"

	machine := testMachine("node-migrate-tpm-only", "https://bmc.example.test")
	machine.Spec.Netboot().Redfish = nil
	machine.Status.TPM = &v1alpha3.TPMStatus{EKPublicKey: legacyEK}

	reconciler := newTestReconciler(t, machine)

	result, updated := reconcileMachine(t, reconciler, machine.Name)
	require.Positive(t, result.RequeueAfter)
	require.NotNil(t, updated.Spec.Netboot().TPM)
	require.Equal(t, legacyEK, updated.Spec.Netboot().TPM.EKPublicKey)

	result, updated = reconcileMachine(t, reconciler, machine.Name)
	require.Positive(t, result.RequeueAfter)
	require.Empty(t, updated.Status.TPM.EKPublicKey)

	result, _ = reconcileMachine(t, reconciler, machine.Name)
	require.Zero(t, result.RequeueAfter)
}

func TestPoolCacheKeyIncludesCertificateFingerprint(t *testing.T) {
	srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/redfish/v1/Systems":
			_, _ = w.Write([]byte(`{"Members":[{"@odata.id":"/redfish/v1/Systems/1"}]}`))
		default:
			http.NotFound(w, r)
		}
	}))
	t.Cleanup(srv.Close)

	pool := NewPool()
	t.Cleanup(pool.Close)

	fingerprint := tlsServerFingerprint(srv)
	cached, err := pool.Get(t.Context(), srv.URL, fingerprint, "admin", "secret", "")
	require.NoError(t, err)

	again, err := pool.Get(t.Context(), srv.URL, fingerprint, "admin", "secret", "")
	require.NoError(t, err)
	require.Same(t, cached, again)

	wrongFingerprint := strings.Repeat("00:", 31) + "00"
	other, err := pool.Get(t.Context(), srv.URL, wrongFingerprint, "admin", "secret", "")
	require.ErrorIs(t, err, errTLSCertPin)
	require.Nil(t, other)
}

func TestRedfishReconcilerVerifiesTrustedCertificate(t *testing.T) {
	t.Run("reachable", func(t *testing.T) {
		srv, _, resetCalls, _ := testBMC(t)
		machine := testMachine("node-reachable", srv.URL)
		machine.Spec.Netboot().Redfish.CertFingerprint = tlsServerFingerprint(srv)

		reconciler := newTestReconciler(t, machine, testSecret())
		result, updated := reconcileMachine(t, reconciler, machine.Name)

		require.Equal(t, 5*time.Minute, result.RequeueAfter)
		requireRedfishCondition(t, updated, metav1.ConditionTrue, ReasonReachable)
		require.Zero(t, resetCalls.Load(), "verification must only read power state")
	})

	t.Run("certificate mismatch", func(t *testing.T) {
		srv, _, _, _ := testBMC(t)
		machine := testMachine("node-mismatch", srv.URL)
		machine.Spec.Netboot().Redfish.DeviceID = ""
		machine.Spec.Netboot().Redfish.CertFingerprint = strings.Repeat("00:", 31) + "00"

		reconciler := newTestReconciler(t, machine, testSecret())
		_, updated := reconcileMachine(t, reconciler, machine.Name)

		condition := requireRedfishCondition(t, updated, metav1.ConditionFalse, ReasonCertificateMismatch)
		require.Contains(t, condition.Message, "TLS cert SHA256 mismatch")
	})

	t.Run("unreachable", func(t *testing.T) {
		srv := httptest.NewTLSServer(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}))
		url := srv.URL
		fingerprint := tlsServerFingerprint(srv)
		srv.Close()

		machine := testMachine("node-unreachable", url)
		machine.Spec.Netboot().Redfish.CertFingerprint = fingerprint

		reconciler := newTestReconciler(t, machine, testSecret())
		_, updated := reconcileMachine(t, reconciler, machine.Name)

		requireRedfishCondition(t, updated, metav1.ConditionFalse, ReasonUnreachable)
	})

	t.Run("authentication failed", func(t *testing.T) {
		srv, _, _, _ := testBMC(t)
		machine := testMachine("node-auth", srv.URL)
		machine.Spec.Netboot().Redfish.CertFingerprint = tlsServerFingerprint(srv)
		secret := testSecret()
		secret.Data["password"] = []byte("wrong")

		reconciler := newTestReconciler(t, machine, secret)
		_, updated := reconcileMachine(t, reconciler, machine.Name)

		requireRedfishCondition(t, updated, metav1.ConditionFalse, ReasonAuthenticationFailed)
	})
}

func TestRedfishRejectsEmptyCertificatePin(t *testing.T) {
	srv, _, _, _ := testBMC(t)

	_, err := Dial(t.Context(), srv.URL, "", "admin", "secret", "System.Embedded.1")
	require.ErrorIs(t, err, errTLSCertPin)

	c := &Client{
		session: &bmcSession{
			httpClient: newHTTPClient(""),
			baseURL:    srv.URL,
			user:       "admin",
			pass:       "secret",
		},
		deviceID: "System.Embedded.1",
	}
	_, err = c.PowerState(t.Context())
	require.ErrorIs(t, err, errTLSCertPin)
}

func newTestReconciler(t *testing.T, objects ...client.Object) *Reconciler {
	t.Helper()

	c := fake.NewClientBuilder().
		WithScheme(testScheme(t)).
		WithObjects(objects...).
		WithStatusSubresource(&v1alpha3.Machine{}).
		Build()
	pool := NewPool()
	t.Cleanup(pool.Close)

	return &Reconciler{Client: c, Pool: pool}
}

func reconcileMachine(t *testing.T, reconciler *Reconciler, name string) (ctrl.Result, v1alpha3.Machine) {
	t.Helper()

	result, err := reconciler.Reconcile(t.Context(), ctrl.Request{
		NamespacedName: types.NamespacedName{Name: name},
	})
	require.NoError(t, err)

	var machine v1alpha3.Machine
	require.NoError(t, reconciler.Client.Get(t.Context(), types.NamespacedName{Name: name}, &machine))

	return result, machine
}

func requireRedfishCondition(t *testing.T, machine v1alpha3.Machine, status metav1.ConditionStatus, reason string) metav1.Condition {
	t.Helper()

	condition := meta.FindStatusCondition(machine.Status.Conditions, v1alpha3.MachineConditionRedfishReachable)
	require.NotNil(t, condition)
	require.Equal(t, status, condition.Status)
	require.Equal(t, reason, condition.Reason)

	return *condition
}
