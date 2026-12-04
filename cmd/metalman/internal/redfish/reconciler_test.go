// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package redfish

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/event"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
)

func TestObserveUntrustedCertificate(t *testing.T) {
	var httpRequests atomic.Int64

	srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		httpRequests.Add(1)
		http.Error(w, "observation must not send an HTTP request", http.StatusBadRequest)
	}))
	t.Cleanup(srv.Close)

	fingerprint, err := ObserveUntrustedCertificate(t.Context(), srv.URL+"/redfish/v1")
	require.NoError(t, err)
	require.Equal(t, v1alpha3.SHA256Fingerprint(srv.Certificate().Raw), fingerprint)
	require.Zero(t, httpRequests.Load(), "observation must only perform a TLS handshake")
}

func TestObserveUntrustedCertificateRequiresHTTPS(t *testing.T) {
	_, err := ObserveUntrustedCertificate(t.Context(), "http://127.0.0.1:8080/redfish/v1")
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

	machine := testMachine("node-migrate", "https://bmc.example.test")
	machine.Status.Redfish = &v1alpha3.RedfishStatus{
		CertFingerprint:         legacyFingerprint,
		ObservedCertFingerprint: "observed-fingerprint",
	}

	reconciler := newTestReconciler(t, machine)

	result, updated := reconcileMachine(t, reconciler, machine.Name)
	require.Positive(t, result.RequeueAfter)
	require.Equal(t, legacyFingerprint, updated.Spec.Netboot().Redfish.CertFingerprint)

	result, updated = reconcileMachine(t, reconciler, machine.Name)
	require.Positive(t, result.RequeueAfter)
	require.NotNil(t, updated.Status.Redfish)
	require.Empty(t, updated.Status.Redfish.CertFingerprint)
	require.Equal(t, "observed-fingerprint", updated.Status.Redfish.ObservedCertFingerprint)
}

func TestRedfishReconcilerSkipsMalformedLegacyTrust(t *testing.T) {
	machine := testMachine("node-malformed-legacy", "https://bmc.example.test")
	machine.Status.Redfish = &v1alpha3.RedfishStatus{CertFingerprint: "not-a-fingerprint"}

	reconciler := newTestReconciler(t, machine)

	result, updated := reconcileMachine(t, reconciler, machine.Name)
	require.Positive(t, result.RequeueAfter)
	require.Empty(t, updated.Spec.Netboot().Redfish.CertFingerprint)
	require.Empty(t, updated.Status.Redfish.CertFingerprint)
}

func TestRedfishReconcilerClearsConditionWhenRedfishRemoved(t *testing.T) {
	machine := testMachine("node-no-redfish", "https://bmc.example.test")
	machine.Spec.Netboot().Redfish = nil
	machine.Status.Conditions = []metav1.Condition{{
		Type:               v1alpha3.MachineConditionRedfishReachable,
		Status:             metav1.ConditionTrue,
		Reason:             ReasonReachable,
		ObservedGeneration: machine.Generation,
	}}

	reconciler := newTestReconciler(t, machine)

	_, updated := reconcileMachine(t, reconciler, machine.Name)
	require.Nil(t, meta.FindStatusCondition(updated.Status.Conditions, v1alpha3.MachineConditionRedfishReachable))
}

func TestRedfishMachineEventsAdmitStaleConditionWithoutNetboot(t *testing.T) {
	events := redfishMachineEvents()

	withNetboot := testMachine("with-netboot", "https://bmc.example.test")

	withoutNetboot := testMachine("without-netboot", "https://bmc.example.test")
	withoutNetboot.Spec.Host.Netboot = nil

	stale := testMachine("stale-condition", "https://bmc.example.test")
	stale.Spec.Host.Netboot = nil
	stale.Status.Conditions = []metav1.Condition{{
		Type:   v1alpha3.MachineConditionRedfishReachable,
		Status: metav1.ConditionFalse,
		Reason: ReasonUnreachable,
	}}

	tests := []struct {
		name    string
		machine *v1alpha3.Machine
		want    bool
	}{
		{name: "netboot", machine: withNetboot, want: true},
		{name: "no netboot", machine: withoutNetboot, want: false},
		{name: "stale condition", machine: stale, want: true},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			require.Equal(t, tc.want, events.Create(event.CreateEvent{Object: tc.machine}))
			require.Equal(t, tc.want, events.Generic(event.GenericEvent{Object: tc.machine}))
		})
	}

	require.False(t, events.Create(event.CreateEvent{Object: &corev1.Secret{}}))
	require.False(t, events.Generic(event.GenericEvent{Object: &corev1.Secret{}}))
}

func TestRedfishReconcilerPersistsObservationWhenConditionUnchanged(t *testing.T) {
	srv, _, _, _ := testBMC(t)
	fingerprint := tlsServerFingerprint(srv)

	machine := testMachine("node-observation-update", srv.URL)
	machine.Spec.Netboot().Redfish.CertFingerprint = fingerprint
	machine.Status.Redfish = &v1alpha3.RedfishStatus{ObservedCertFingerprint: "stale"}
	machine.Status.Conditions = []metav1.Condition{{
		Type:               v1alpha3.MachineConditionRedfishReachable,
		Status:             metav1.ConditionTrue,
		Reason:             ReasonReachable,
		Message:            "Redfish endpoint is reachable with the trusted certificate",
		ObservedGeneration: machine.Generation,
	}}

	reconciler := newTestReconciler(t, machine, testSecret())

	_, updated := reconcileMachine(t, reconciler, machine.Name)
	require.Equal(t, fingerprint, updated.Status.Redfish.ObservedCertFingerprint)
}

func TestRedfishDialRequiresHTTPS(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}))
	t.Cleanup(srv.Close)

	_, err := Dial(t.Context(), srv.URL, "fp", "admin", "secret", "1")
	require.ErrorContains(t, err, "must use https")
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

func TestPoolCacheKeyIncludesRequestedDeviceID(t *testing.T) {
	srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !testSessionAuth(w, r) {
			return
		}

		switch r.URL.Path {
		case "/redfish/v1/Systems/1":
			writeSystem(w, "On")
		case "/redfish/v1/Systems/2":
			writeSystem(w, "Off")
		default:
			http.NotFound(w, r)
		}
	}))
	t.Cleanup(srv.Close)

	pool := NewPool()
	t.Cleanup(pool.Close)

	fingerprint := tlsServerFingerprint(srv)

	first, err := pool.Get(t.Context(), srv.URL, fingerprint, "admin", "secret", "1")
	require.NoError(t, err)
	require.Equal(t, "1", first.deviceID)

	second, err := pool.Get(t.Context(), srv.URL, fingerprint, "admin", "secret", "2")
	require.NoError(t, err)
	require.Equal(t, "2", second.deviceID)
	require.NotSame(t, first, second)

	state, err := second.PowerState(t.Context())
	require.NoError(t, err)
	require.Equal(t, PowerOff, state)

	again, err := pool.Get(t.Context(), srv.URL, fingerprint, "admin", "secret", "2")
	require.NoError(t, err)
	require.Same(t, second, again)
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

	t.Run("rotated certificate on cached client", func(t *testing.T) {
		srv, _, _, _ := testBMC(t)
		machine := testMachine("node-rotated", srv.URL)
		machine.Spec.Netboot().Redfish.CertFingerprint = tlsServerFingerprint(srv)

		reconciler := newTestReconciler(t, machine, testSecret())
		_, updated := reconcileMachine(t, reconciler, machine.Name)
		requireRedfishCondition(t, updated, metav1.ConditionTrue, ReasonReachable)

		// Rotate the certificate while the pool still holds a client pinned
		// to the old one. Close idle connections on both sides so the next
		// authenticated read performs a fresh handshake, fails the pin, and
		// records the new certificate instead of reporting the endpoint as
		// merely unreachable.
		rotatedCertificate := testServerCertificate(t)
		rotatedFingerprint := v1alpha3.SHA256Fingerprint(rotatedCertificate.Leaf.Raw)
		srv.TLS.Certificates = []tls.Certificate{rotatedCertificate}
		srv.CloseClientConnections()

		cached, err := reconciler.Pool.Get(
			t.Context(), srv.URL, machine.Spec.Netboot().Redfish.CertFingerprint,
			"admin", "secret", machine.Spec.Netboot().Redfish.DeviceID,
		)
		require.NoError(t, err)
		cached.session.httpClient.CloseIdleConnections()

		_, updated = reconcileMachine(t, reconciler, machine.Name)
		requireRedfishCondition(t, updated, metav1.ConditionFalse, ReasonCertificateMismatch)
		require.Equal(t, rotatedFingerprint, updated.Status.Redfish.ObservedCertFingerprint)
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
			httpClient: newVerifiedHTTPClient(""),
			baseURL:    srv.URL,
			user:       "admin",
			pass:       "secret",
		},
		deviceID: "System.Embedded.1",
	}
	_, err = c.PowerState(t.Context())
	require.ErrorIs(t, err, errTLSCertPin)
}

func testServerCertificate(t *testing.T) tls.Certificate {
	t.Helper()

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	require.NoError(t, err)

	now := time.Now()
	template := x509.Certificate{
		SerialNumber: big.NewInt(1),
		Subject:      pkix.Name{CommonName: "localhost"},
		NotBefore:    now.Add(-time.Hour),
		NotAfter:     now.Add(time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature | x509.KeyUsageKeyEncipherment,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		DNSNames:     []string{"localhost"},
		IPAddresses:  []net.IP{net.ParseIP("127.0.0.1")},
	}

	der, err := x509.CreateCertificate(rand.Reader, &template, &template, &key.PublicKey, key)
	require.NoError(t, err)

	leaf, err := x509.ParseCertificate(der)
	require.NoError(t, err)

	return tls.Certificate{
		Certificate: [][]byte{der},
		PrivateKey:  key,
		Leaf:        leaf,
	}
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
