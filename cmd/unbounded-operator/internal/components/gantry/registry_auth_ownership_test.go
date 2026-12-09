// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package gantry

import (
	"testing"

	"github.com/stretchr/testify/require"
	appsv1 "k8s.io/api/apps/v1"
	coordinationv1 "k8s.io/api/coordination/v1"
	corev1 "k8s.io/api/core/v1"
	rbacv1 "k8s.io/api/rbac/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	"github.com/Azure/unbounded/internal/registryauth"
)

// TestRegistryAuthRetiresOnlyOwnedLegacyObjects verifies that the operator
// deletes each object of the per-node installer only when it owns it, leaves an
// unowned object at the same name alone, and deletes the DaemonSet first and the
// objects its pods used after it.
func TestRegistryAuthRetiresOnlyOwnedLegacyObjects(t *testing.T) {
	legacy := func(owned bool) []client.Object {
		metadata := ownedAuthMetadata()
		if !owned {
			metadata.Labels = map[string]string{"app.kubernetes.io/managed-by": "customer"}
		}

		lease := metadata
		lease.Name = "gantry-acr-auth-restart"

		return []client.Object{
			&appsv1.DaemonSet{ObjectMeta: metadata},
			&corev1.ServiceAccount{ObjectMeta: metadata},
			&rbacv1.RoleBinding{ObjectMeta: metadata},
			&rbacv1.Role{ObjectMeta: metadata},
			&coordinationv1.Lease{ObjectMeta: lease},
			&corev1.ConfigMap{ObjectMeta: metadata},
		}
	}

	env := testEnv(t, append(legacy(true), authSource("mode: external"))...)
	operations, _, err := planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)

	var (
		deleted []string
		earlier []component.ObjectRef
	)

	for _, op := range operations {
		if op.Kind != component.OpDelete {
			continue
		}

		deleted = append(deleted, op.Object.GetKind())
		require.Subset(t, op.DependsOn, earlier, "%s must be deleted after the legacy objects before it", op.Object.GetKind())
		earlier = append(earlier, op.Ref())
	}

	require.Equal(t, []string{"DaemonSet", "ServiceAccount", "RoleBinding", "Role", "Lease", "ConfigMap"}, deleted)

	env = testEnv(t, append(legacy(false), authSource("mode: external"))...)
	operations, _, err = planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.Empty(t, kindsOfDeletions(operations), "unowned objects at the legacy names must not be retired")
}

// TestRegistryAuthStopsReadingRetiredLegacyObjects verifies that once a pass
// finds no legacy object to delete, later passes stop reading them.
func TestRegistryAuthStopsReadingRetiredLegacyObjects(t *testing.T) {
	daemonSet := &appsv1.DaemonSet{ObjectMeta: ownedAuthMetadata()}
	counting := &countingClient{Client: testEnv(t, authSource("mode: external"), daemonSet).Client}
	env := &component.Env{Client: counting, Namespace: component.DefaultNamespace}
	legacy := &legacyRetirement{}

	operations, _, err := planRegistryAuth(t.Context(), env, legacy)
	require.NoError(t, err)
	require.True(t, kindsOfDeletions(operations)["DaemonSet"])
	require.False(t, legacy.done.Load(), "legacy objects still to delete must be read again")

	require.NoError(t, counting.Delete(t.Context(), daemonSet))

	_, _, err = planRegistryAuth(t.Context(), env, legacy)
	require.NoError(t, err)
	require.True(t, legacy.done.Load())

	before := counting.gets
	_, _, err = planRegistryAuth(t.Context(), env, legacy)
	require.NoError(t, err)

	reads := counting.gets - before
	counting.gets = 0
	_, _, err = planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.Equal(t, reads+6, counting.gets, "a pass without the memo reads the six legacy objects the memo skips")
}

// kindsOfDeletions returns the set of object kinds that a plan deletes.
func kindsOfDeletions(operations []component.Operation) map[string]bool {
	kinds := map[string]bool{}

	for _, op := range operations {
		if op.Kind == component.OpDelete {
			kinds[op.Object.GetKind()] = true
		}
	}

	return kinds
}

// TestRegistryAuthLeavesNodeLabelsToTheAgents verifies that the operator never
// writes the registry-auth labels, which each agent owns on its own Node. When
// the publication is gone, for example deleted by hand while nodes still run
// the managed provider, the agents read its absence as the external policy, so
// the operator writes nothing and waits for them to remove the provider.
func TestRegistryAuthLeavesNodeLabelsToTheAgents(t *testing.T) {
	node := registryAuthFlexNode("flex-a", reported("0123456789abcdef", registryauth.StateConfigured), "")
	env := testEnv(t, authSource("mode: external"), node)

	operations, result, err := planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.Empty(t, operations, "the operator must not write Node labels or republish the external policy")
	require.False(t, result.Ready)
	require.Contains(t, result.Message, "flex-a still reports registry-auth policy 0123456789abcdef")
}

var (
	_ = corev1.ServiceAccount{}
	_ = registryauth.IdentityRoleName
)
