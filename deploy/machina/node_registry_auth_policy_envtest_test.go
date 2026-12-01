// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package machina

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/client-go/kubernetes"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/envtest"
	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/hack/cmd/render-manifests/render"
	"github.com/Azure/unbounded/internal/registryauth"
)

const nodeRegistryAuthPolicyAccess = "unbounded-node-registry-auth-policy"

// The unbounded-agent and AKS Flex Node daemons can read the registry-auth
// policy, including the list and watch that select it by name before it is
// published, and nothing else.
func TestEnvtestNodeRegistryAuthPolicyAccess(t *testing.T) {
	assets := os.Getenv("KUBEBUILDER_ASSETS")
	if assets == "" {
		t.Skip("set KUBEBUILDER_ASSETS for real API server tests")
	}

	env := &envtest.Environment{BinaryAssetsDirectory: assets}

	cfg, err := env.Start()
	require.NoError(t, err)
	t.Cleanup(func() { require.NoError(t, env.Stop()) })

	admin, err := client.New(cfg, client.Options{})
	require.NoError(t, err)

	ctx := t.Context()
	namespace := registryauth.PolicyNamespace

	require.NoError(t, admin.Create(ctx, &corev1.Namespace{ObjectMeta: metav1.ObjectMeta{Name: namespace}}))

	for _, object := range nodeRegistryAuthPolicyObjects(t, namespace) {
		require.NoError(t, admin.Create(ctx, object), "apply %s %s", object.GetKind(), object.GetName())
	}

	byName := metav1.ListOptions{FieldSelector: "metadata.name=" + registryauth.PolicyConfigMapName}

	for _, group := range []string{"unbounded-agent-daemons", "aks-flex-node-daemons"} {
		t.Run(group, func(t *testing.T) {
			user, err := env.AddUser(envtest.User{Name: "system:node:flex-a", Groups: []string{"system:nodes", group}}, nil)
			require.NoError(t, err)

			daemon, err := kubernetes.NewForConfig(user.Config())
			require.NoError(t, err)

			configMaps := daemon.CoreV1().ConfigMaps(namespace)

			// RBAC loads the binding asynchronously: wait until the daemon may
			// get the policy, which is not published yet.
			require.Eventually(t, func() bool {
				_, err := configMaps.Get(ctx, registryauth.PolicyConfigMapName, metav1.GetOptions{})
				return apierrors.IsNotFound(err)
			}, time.Minute, 100*time.Millisecond, "the daemon cannot get the unpublished policy")

			_, err = configMaps.List(ctx, byName)
			require.NoError(t, err, "list the policy by name")

			watch, err := configMaps.Watch(ctx, byName)
			require.NoError(t, err, "watch the policy by name")
			watch.Stop()

			_, err = configMaps.List(ctx, metav1.ListOptions{})
			requireForbidden(t, err, "list every ConfigMap")

			_, err = configMaps.Get(ctx, "gantry-config", metav1.GetOptions{})
			requireForbidden(t, err, "get another ConfigMap")

			_, err = daemon.CoreV1().ConfigMaps(metav1.NamespaceDefault).Get(ctx, registryauth.PolicyConfigMapName, metav1.GetOptions{})
			requireForbidden(t, err, "get the name in another namespace")

			_, err = configMaps.Create(ctx, &corev1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: registryauth.PolicyConfigMapName}}, metav1.CreateOptions{})
			requireForbidden(t, err, "publish a policy")
		})
	}
}

// nodeRegistryAuthPolicyObjects returns the shipped Role and RoleBinding that
// let node daemons read the registry-auth policy, rendered for namespace.
func nodeRegistryAuthPolicyObjects(t *testing.T, namespace string) []*unstructured.Unstructured {
	t.Helper()

	rendered := t.TempDir()
	require.NoError(t, render.Render(".", rendered, map[string]string{"Namespace": namespace}))

	data, err := os.ReadFile(filepath.Join(rendered, "08-node-registry-auth-rbac.yaml"))
	require.NoError(t, err)

	var objects []*unstructured.Unstructured

	for _, document := range strings.Split(string(data), "\n---") {
		object := &unstructured.Unstructured{}
		require.NoError(t, yaml.Unmarshal([]byte(document), &object.Object))

		if object.GetName() == nodeRegistryAuthPolicyAccess {
			objects = append(objects, object)
		}
	}

	require.Len(t, objects, 2)

	return objects
}

func requireForbidden(t *testing.T, err error, action string) {
	t.Helper()

	require.Error(t, err, action)
	require.True(t, apierrors.IsForbidden(err), "%s: unexpected error %v", action, err)
}
