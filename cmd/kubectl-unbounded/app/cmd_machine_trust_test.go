// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package app

import (
	"bytes"
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"encoding/pem"
	"io"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	v1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
)

const (
	testTrustRedfishFingerprint  = "01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef"
	otherTrustRedfishFingerprint = "ff:ee:dd:cc:bb:aa:99:88:77:66:55:44:33:22:11:00:ff:ee:dd:cc:bb:aa:99:88:77:66:55:44:33:22:11:00"
)

func TestRunMachineTrustRequiresObservedValues(t *testing.T) {
	t.Parallel()

	machine := newTrustTestMachine("", "")
	machine.Status.Redfish = nil

	c := newTrustTestClient(t, machine)

	var out bytes.Buffer

	err := runMachineTrust(context.Background(), c, machine.Name, machineTrustOptions{
		yes:     true,
		timeout: 10 * time.Millisecond,
	}, strings.NewReader(""), &out)

	require.Error(t, err)
	require.Contains(t, err.Error(), "no observed Redfish certificate fingerprint or TPM EK public key")
	require.Contains(t, out.String(), "metalman must observe first")
	require.Contains(t, out.String(), "--redfish-cert-fingerprint")
}

func TestRunMachineTrustWritesObservedValues(t *testing.T) {
	t.Parallel()

	ekPEM, ekFingerprint := newTrustTestEKPublicKey(t)
	observedAt := metav1.NewTime(time.Date(2026, time.December, 3, 12, 0, 0, 0, time.UTC))

	machine := newTrustTestMachine("", "")
	machine.Generation = 1
	machine.Status.Redfish = &v1alpha3.RedfishStatus{
		CertFingerprint:         "legacy-redfish-pin",
		ObservedCertFingerprint: testTrustRedfishFingerprint,
		ObservedAt:              &observedAt,
	}
	machine.Status.TPM = &v1alpha3.TPMStatus{
		EKPublicKey:         "legacy-tpm-key",
		ObservedEKPublicKey: ekPEM,
		ObservedAt:          &observedAt,
		ObservedFrom:        "192.0.2.25",
	}
	machine.Status.Conditions = []metav1.Condition{{
		Type:               v1alpha3.MachineConditionRedfishReachable,
		Status:             metav1.ConditionTrue,
		Reason:             "Reachable",
		Message:            "Redfish endpoint is reachable",
		ObservedGeneration: 1,
	}}

	c := newTrustTestClient(t, machine)

	var out bytes.Buffer

	err := runMachineTrust(context.Background(), c, machine.Name, machineTrustOptions{
		yes:     true,
		timeout: time.Second,
	}, strings.NewReader(""), &out)
	require.NoError(t, err)

	var updated v1alpha3.Machine
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: machine.Name}, &updated))
	require.Equal(t, testTrustRedfishFingerprint, updated.Spec.Netboot().Redfish.CertFingerprint)
	require.Equal(t, ekPEM, updated.Spec.Netboot().TPM.EKPublicKey)

	require.Contains(t, out.String(), testTrustRedfishFingerprint)
	require.Contains(t, out.String(), ekFingerprint)
	require.Contains(t, out.String(), "192.0.2.25")
	require.Contains(t, out.String(), "legacy-redfish-pin")
	require.Contains(t, out.String(), "Redfish is reachable with the trusted certificate")
}

func TestRunMachineTrustTPMOnlyDoesNotWaitForRedfish(t *testing.T) {
	t.Parallel()

	ekPEM, _ := newTrustTestEKPublicKey(t)

	machine := newTrustTestMachine("", "")
	machine.Spec.Netboot().Redfish = nil
	machine.Status.TPM = &v1alpha3.TPMStatus{
		ObservedEKPublicKey: ekPEM,
		ObservedFrom:        "192.0.2.30",
	}

	c := newTrustTestClient(t, machine)

	var out bytes.Buffer

	err := runMachineTrust(context.Background(), c, machine.Name, machineTrustOptions{
		yes:     true,
		timeout: 10 * time.Millisecond,
	}, strings.NewReader(""), &out)
	require.NoError(t, err)

	var updated v1alpha3.Machine
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: machine.Name}, &updated))
	require.Equal(t, ekPEM, updated.Spec.Netboot().TPM.EKPublicKey)
	require.Contains(t, out.String(), "The next TPM attestation will use the trusted EK public key")
	require.NotContains(t, out.String(), "Waiting for metalman")
}

func TestRunMachineTrustRejectsManualObservedMismatch(t *testing.T) {
	t.Parallel()

	machine := newTrustTestMachine("", "")
	machine.Status.Redfish = &v1alpha3.RedfishStatus{
		ObservedCertFingerprint: testTrustRedfishFingerprint,
	}

	c := newTrustTestClient(t, machine)

	var out bytes.Buffer

	err := runMachineTrust(context.Background(), c, machine.Name, machineTrustOptions{
		redfishCertFingerprint: otherTrustRedfishFingerprint,
		yes:                    true,
		timeout:                10 * time.Millisecond,
	}, strings.NewReader(""), &out)

	require.Error(t, err)
	require.Contains(t, err.Error(), "does not match observed")

	var updated v1alpha3.Machine
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: machine.Name}, &updated))
	require.Empty(t, updated.Spec.Netboot().Redfish.CertFingerprint)
}

func TestRunMachineTrustRequiresReplaceForDifferentTrustedValue(t *testing.T) {
	t.Parallel()

	machine := newTrustTestMachine(otherTrustRedfishFingerprint, "")
	machine.Status.Redfish = &v1alpha3.RedfishStatus{
		ObservedCertFingerprint: testTrustRedfishFingerprint,
	}

	c := newTrustTestClient(t, machine)

	var out bytes.Buffer

	err := runMachineTrust(context.Background(), c, machine.Name, machineTrustOptions{
		yes:     true,
		timeout: 10 * time.Millisecond,
	}, strings.NewReader(""), &out)

	require.Error(t, err)
	require.Contains(t, err.Error(), "--replace")
}

func TestRunMachineTrustReplaceOverwritesDifferentTrustedValue(t *testing.T) {
	t.Parallel()

	machine := newTrustTestMachine(otherTrustRedfishFingerprint, "")
	machine.Generation = 2
	machine.Status.Redfish = &v1alpha3.RedfishStatus{
		ObservedCertFingerprint: testTrustRedfishFingerprint,
	}
	machine.Status.Conditions = []metav1.Condition{{
		Type:               v1alpha3.MachineConditionRedfishReachable,
		Status:             metav1.ConditionTrue,
		Reason:             "Reachable",
		ObservedGeneration: 2,
	}}

	c := newTrustTestClient(t, machine)

	var out bytes.Buffer

	err := runMachineTrust(context.Background(), c, machine.Name, machineTrustOptions{
		redfish: true,
		yes:     true,
		replace: true,
		timeout: time.Second,
	}, strings.NewReader(""), &out)
	require.NoError(t, err)

	var updated v1alpha3.Machine
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: machine.Name}, &updated))
	require.Equal(t, testTrustRedfishFingerprint, updated.Spec.Netboot().Redfish.CertFingerprint)
}

func TestRunMachineTrustReplaceOnlySelectedAnchor(t *testing.T) {
	t.Parallel()

	trustedEK, _ := newTrustTestEKPublicKey(t)
	observedEK, _ := newTrustTestEKPublicKey(t)

	machine := newTrustTestMachine(otherTrustRedfishFingerprint, trustedEK)
	machine.Status.Redfish = &v1alpha3.RedfishStatus{
		ObservedCertFingerprint: testTrustRedfishFingerprint,
	}
	machine.Status.TPM = &v1alpha3.TPMStatus{ObservedEKPublicKey: observedEK}
	machine.Status.Conditions = []metav1.Condition{{
		Type:               v1alpha3.MachineConditionRedfishReachable,
		Status:             metav1.ConditionTrue,
		Reason:             "Reachable",
		ObservedGeneration: machine.Generation,
	}}

	c := newTrustTestClient(t, machine)

	var out bytes.Buffer

	err := runMachineTrust(context.Background(), c, machine.Name, machineTrustOptions{
		redfish: true,
		yes:     true,
		replace: true,
		timeout: time.Second,
	}, strings.NewReader(""), &out)
	require.NoError(t, err)

	var updated v1alpha3.Machine
	require.NoError(t, c.Get(context.Background(), client.ObjectKey{Name: machine.Name}, &updated))
	require.Equal(t, testTrustRedfishFingerprint, updated.Spec.Netboot().Redfish.CertFingerprint)
	require.Equal(t, trustedEK, updated.Spec.Netboot().TPM.EKPublicKey,
		"replacing Redfish must not replace the trusted TPM EK")
}

func TestRunMachineTrustSameValueIsNoOp(t *testing.T) {
	t.Parallel()

	machine := newTrustTestMachine(testTrustRedfishFingerprint, "")
	machine.Status.Redfish = &v1alpha3.RedfishStatus{
		ObservedCertFingerprint: testTrustRedfishFingerprint,
	}
	machine.Status.Conditions = []metav1.Condition{{
		Type:               v1alpha3.MachineConditionRedfishReachable,
		Status:             metav1.ConditionTrue,
		Reason:             "Reachable",
		ObservedGeneration: machine.Generation,
	}}

	c := newTrustTestClient(t, machine)

	var out bytes.Buffer

	err := runMachineTrust(context.Background(), c, machine.Name, machineTrustOptions{
		timeout: 10 * time.Millisecond,
	}, machineTrustErrorReader{}, &out)
	require.NoError(t, err)
	require.Contains(t, out.String(), "already up to date")
}

func TestWaitForMachineRedfishReachableSuccess(t *testing.T) {
	t.Parallel()

	machine := newTrustTestMachine(testTrustRedfishFingerprint, "")
	machine.Generation = 4
	machine.Status.Conditions = []metav1.Condition{{
		Type:               v1alpha3.MachineConditionRedfishReachable,
		Status:             metav1.ConditionTrue,
		Reason:             "Reachable",
		ObservedGeneration: 4,
	}}

	c := newTrustTestClient(t, machine)

	var out bytes.Buffer

	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()

	require.NoError(t, waitForMachineRedfishReachable(ctx, c, machine.Name, machine.Generation, &out))
	require.Contains(t, out.String(), "Redfish is reachable")
}

func TestNewMachineCommandGroupIncludesTrust(t *testing.T) {
	t.Parallel()

	cmd := newMachineCommandGroup(newMachineCommandRuntime())
	trust, _, err := cmd.Find([]string{"trust"})
	require.NoError(t, err)
	require.Equal(t, "trust NAME", trust.Use)
}

func newTrustTestMachine(redfishFingerprint, tpmEKPublicKey string) *v1alpha3.Machine {
	machine := &v1alpha3.Machine{
		ObjectMeta: metav1.ObjectMeta{
			Name: "machine-1",
		},
		Spec: v1alpha3.MachineSpec{
			Host: &v1alpha3.HostSpec{
				Netboot: &v1alpha3.PXESpec{
					Redfish: &v1alpha3.RedfishSpec{
						URL:      "https://bmc.example.test",
						Username: "admin",
					},
				},
			},
		},
	}

	machine.Spec.Netboot().Redfish.CertFingerprint = redfishFingerprint

	if tpmEKPublicKey != "" {
		machine.Spec.Netboot().TPM = &v1alpha3.TPMSpec{EKPublicKey: tpmEKPublicKey}
	}

	return machine
}

func newTrustTestClient(t *testing.T, machine *v1alpha3.Machine) client.WithWatch {
	t.Helper()

	scheme := runtime.NewScheme()
	require.NoError(t, v1alpha3.AddToScheme(scheme))

	return fake.NewClientBuilder().WithScheme(scheme).WithObjects(machine).Build()
}

func newTrustTestEKPublicKey(t *testing.T) (string, string) {
	t.Helper()

	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	require.NoError(t, err)

	der, err := x509.MarshalPKIXPublicKey(&key.PublicKey)
	require.NoError(t, err)

	return string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: der})),
		v1alpha3.SHA256Fingerprint(der)
}

type machineTrustErrorReader struct{}

func (machineTrustErrorReader) Read([]byte) (int, error) {
	return 0, io.ErrUnexpectedEOF
}
