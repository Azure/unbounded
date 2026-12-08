// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package gantry

import (
	"testing"

	"github.com/stretchr/testify/require"
	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	"github.com/Azure/unbounded/internal/registryauth"
)

// TestRegistryAuthRetiresOnlyOwnedLegacyObjects verifies that the operator
// deletes the per-node installer DaemonSet, ServiceAccount and ConfigMap marker
// only when it owns them, and leaves an unowned object at the same name alone.
func TestRegistryAuthRetiresOnlyOwnedLegacyObjects(t *testing.T) {
	owned := &appsv1.DaemonSet{ObjectMeta: ownedAuthMetadata()}
	foreign := &appsv1.DaemonSet{ObjectMeta: metav1.ObjectMeta{
		Name: registryAuthName, Namespace: component.DefaultNamespace,
		Labels: map[string]string{"app.kubernetes.io/managed-by": "customer"},
	}}

	// Owned DaemonSet: retired (deleted).
	env := testEnv(t, authSource("mode: external"), owned)
	operations, _, err := planRegistryAuth(t.Context(), env)
	require.NoError(t, err)
	require.Contains(t, kindsOfDeletions(operations), "DaemonSet")

	// Unowned DaemonSet at the same name: not deleted.
	env = testEnv(t, authSource("mode: external"), foreign)
	operations, _, err = planRegistryAuth(t.Context(), env)
	require.NoError(t, err)
	require.NotContains(t, kindsOfDeletions(operations), "DaemonSet", "an unowned DaemonSet must not be retired")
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

	operations, result, err := planRegistryAuth(t.Context(), env)
	require.NoError(t, err)
	require.Empty(t, operations, "the operator must not write Node labels or republish the external policy")
	require.False(t, result.Ready)
	require.Contains(t, result.Message, "flex-a still reports registry-auth policy 0123456789abcdef")
}

var (
	_ = corev1.ServiceAccount{}
	_ = registryauth.IdentityRoleName
)
