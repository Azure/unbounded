// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package machina

import (
	"os"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	rbacv1 "k8s.io/api/rbac/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	apimeta "k8s.io/apimachinery/pkg/api/meta"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	clientgoscheme "k8s.io/client-go/kubernetes/scheme"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/envtest"
	"sigs.k8s.io/yaml"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
)

const aksFlexNodeDaemonPolicy = "unbounded-aks-flex-node-daemon-machine"

// An AKS Flex Node daemon registers and reports only on the Machine named after
// its own node, and cannot request provisioning or the operator-owned policy.
func TestEnvtestAKSFlexNodeDaemonMachinePolicy(t *testing.T) {
	assets := os.Getenv("KUBEBUILDER_ASSETS")
	if assets == "" {
		t.Skip("set KUBEBUILDER_ASSETS for real API server tests")
	}

	env := &envtest.Environment{
		BinaryAssetsDirectory: assets,
		CRDDirectoryPaths:     []string{"crd"},
		ErrorIfCRDPathMissing: true,
	}

	cfg, err := env.Start()
	require.NoError(t, err)
	t.Cleanup(func() { require.NoError(t, env.Stop()) })

	scheme := runtime.NewScheme()
	require.NoError(t, clientgoscheme.AddToScheme(scheme))
	require.NoError(t, unboundedv1alpha3.AddToScheme(scheme))

	admin, err := client.New(cfg, client.Options{Scheme: scheme})
	require.NoError(t, err)

	ctx := t.Context()

	for _, object := range aksFlexNodeDaemonObjects(t) {
		require.NoError(t, admin.Create(ctx, object), "apply %s %s", object.GetKind(), object.GetName())
	}

	// Broader RBAC than shipped, so the policy, not RBAC, decides spec updates.
	require.NoError(t, admin.Create(ctx, &rbacv1.ClusterRole{
		ObjectMeta: metav1.ObjectMeta{Name: "test-machine-update"},
		Rules:      []rbacv1.PolicyRule{{APIGroups: []string{"unbounded-cloud.io"}, Resources: []string{"machines"}, Verbs: []string{"update"}}},
	}))
	require.NoError(t, admin.Create(ctx, &rbacv1.ClusterRoleBinding{
		ObjectMeta: metav1.ObjectMeta{Name: "test-machine-update"},
		Subjects:   []rbacv1.Subject{{Kind: rbacv1.GroupKind, APIGroup: rbacv1.GroupName, Name: "aks-flex-node-daemons"}},
		RoleRef:    rbacv1.RoleRef{APIGroup: rbacv1.GroupName, Kind: "ClusterRole", Name: "test-machine-update"},
	}))

	user, err := env.AddUser(envtest.User{Name: "system:node:flex-a", Groups: []string{"system:nodes", "aks-flex-node-daemons"}}, nil)
	require.NoError(t, err)

	daemon, err := client.New(user.Config(), client.Options{Scheme: scheme})
	require.NoError(t, err)

	machine := func(name string, mutate func(*unboundedv1alpha3.Machine)) *unboundedv1alpha3.Machine {
		m := &unboundedv1alpha3.Machine{
			ObjectMeta: metav1.ObjectMeta{Name: name},
			Spec:       unboundedv1alpha3.MachineSpec{Isolation: unboundedv1alpha3.IsolationNSpawn},
		}
		if mutate != nil {
			mutate(m)
		}

		return m
	}

	// Policies load asynchronously: wait until a request that must be denied is.
	require.Eventually(t, func() bool {
		err := daemon.Create(ctx, machine("flex-b", nil), client.DryRunAll)
		return err != nil && strings.Contains(err.Error(), "named after their own node")
	}, time.Minute, 250*time.Millisecond, "the admission policy did not start denying requests")

	requireForbidden(t, daemon.Create(ctx, machine("flex-a", func(m *unboundedv1alpha3.Machine) {
		m.Spec.ProviderID = "azure:///subscriptions/s/resourceGroups/g/providers/Microsoft.Compute/virtualMachines/v"
	})), "only spec.isolation")
	requireForbidden(t, daemon.Create(ctx, machine("flex-a", func(m *unboundedv1alpha3.Machine) {
		m.Spec.RegistryAuth = &unboundedv1alpha3.RegistryAuthPolicy{Mode: "external"}
	})), "only spec.isolation")

	own := machine("flex-a", nil)
	require.NoError(t, daemon.Create(ctx, own))

	own.Spec.ProviderID = "azure:///subscriptions/s/resourceGroups/g/providers/Microsoft.Compute/virtualMachines/v"
	requireForbidden(t, daemon.Update(ctx, own), "update only Machine status")

	require.NoError(t, daemon.Get(ctx, client.ObjectKeyFromObject(own), own))
	apimeta.SetStatusCondition(&own.Status.Conditions, metav1.Condition{
		Type: unboundedv1alpha3.MachineConditionRegistryAuth, Status: metav1.ConditionTrue, Reason: "External", Message: "external",
	})
	require.NoError(t, daemon.Status().Update(ctx, own))

	other := machine("flex-b", nil)
	require.NoError(t, admin.Create(ctx, other))
	apimeta.SetStatusCondition(&other.Status.Conditions, metav1.Condition{
		Type: unboundedv1alpha3.MachineConditionRegistryAuth, Status: metav1.ConditionTrue, Reason: "External", Message: "external",
	})
	requireForbidden(t, daemon.Status().Update(ctx, other), "named after their own node")
}

// aksFlexNodeDaemonObjects returns the shipped RBAC and admission objects for
// AKS Flex Node daemons.
func aksFlexNodeDaemonObjects(t *testing.T) []*unstructured.Unstructured {
	t.Helper()

	data, err := os.ReadFile("07-bootstrapper-rbac.yaml.tmpl")
	require.NoError(t, err)

	var objects []*unstructured.Unstructured

	for _, document := range strings.Split(string(data), "\n---") {
		object := &unstructured.Unstructured{}
		require.NoError(t, yaml.Unmarshal([]byte(document), &object.Object))

		if object.GetName() == aksFlexNodeDaemonPolicy {
			objects = append(objects, object)
		}
	}

	require.Len(t, objects, 4)

	return objects
}

func requireForbidden(t *testing.T, err error, message string) {
	t.Helper()

	require.Error(t, err)
	require.True(t, apierrors.IsForbidden(err), "unexpected error %v", err)
	require.Contains(t, err.Error(), message)
}
