// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package gantry

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"maps"
	"math/big"
	"strings"
	"testing"
	"testing/synctest"
	"time"

	"github.com/stretchr/testify/require"
	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	rbacv1 "k8s.io/api/rbac/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/util/workqueue"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/yaml"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	"github.com/Azure/unbounded/internal/registryauth"
)

const acrUpstream = "upstream_registries:\n  - name: example.azurecr.io\n    endpoint: https://example.azurecr.io\n"

func authSource(policy string) *corev1.ConfigMap {
	if !strings.HasPrefix(policy, "mode:") {
		public, private, err := ed25519.GenerateKey(rand.Reader)
		if err != nil {
			panic(err)
		}

		template := &x509.Certificate{SerialNumber: big.NewInt(1), IsCA: true, BasicConstraintsValid: true, KeyUsage: x509.KeyUsageCertSign}

		cert, err := x509.CreateCertificate(rand.Reader, template, template, public, private)
		if err != nil {
			panic(err)
		}

		cfg := registryauth.Config{
			Mode: registryauth.IdentityBindingMode, Registry: "example.azurecr.io",
			ClientID: "11111111-2222-3333-4444-555555555555", TenantID: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
			SNIName: "proxy.example.com", ProxyAddress: "10.0.0.1", Audience: "api://AzureADTokenExchange",
			CACert: string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: cert})),
		}

		data, err := yaml.Marshal(cfg)
		if err != nil {
			panic(err)
		}

		if policy != "" && policy != "registry: example.azurecr.io" {
			panic("unsupported test policy")
		}

		policy = string(data)
	}

	return &corev1.ConfigMap{ObjectMeta: metav1.ObjectMeta{Name: configName, Namespace: component.DefaultNamespace}, Data: map[string]string{"config.yaml": acrUpstream, registryauth.ConfigKey: policy}}
}

// registryAuthFlexNode seeds an eligible Linux AKS Flex node. reported holds
// the registry-auth labels its agent wrote and message the agent's last message,
// once it has reported.
func registryAuthFlexNode(name string, reported map[string]string, message string) *corev1.Node {
	node := &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: name, Labels: RegistryAuthNodeSelector()}}
	maps.Copy(node.Labels, reported)

	if message != "" {
		node.Annotations = map[string]string{registryauth.MessageAnnotation: message}
	}

	return node
}

// reported returns the labels an agent writes on its Node once it reaches state
// for the policy with this PolicyID.
func reported(policyID string, state registryauth.State) map[string]string {
	return map[string]string{registryauth.PolicyLabel: policyID, registryauth.StateLabel: string(state)}
}

// desiredPolicy returns the policy planRegistryAuth derives from source.
func desiredPolicy(t *testing.T, source *corev1.ConfigMap) registryauth.Config {
	t.Helper()

	cfg, err := registryauth.Derive(source.Data["config.yaml"], source.Data[registryauth.ConfigKey])
	require.NoError(t, err)

	return cfg
}

// publishedPolicy returns the node policy ConfigMap as the operator publishes
// cfg.
func publishedPolicy(t *testing.T, cfg registryauth.Config) *corev1.ConfigMap {
	t.Helper()

	data, err := json.Marshal(registryauth.Publication{Policy: cfg, PublishedAt: time.Now().UTC().Truncate(time.Second)})
	require.NoError(t, err)

	return &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{Name: registryauth.PolicyConfigMapName, Namespace: component.DefaultNamespace},
		Data:       map[string]string{registryauth.PolicyKey: string(data)},
	}
}

// readPublication returns the node policy published in env.
func readPublication(t *testing.T, env *component.Env) registryauth.Publication {
	t.Helper()

	var published corev1.ConfigMap
	require.NoError(t, env.Client.Get(t.Context(), client.ObjectKey{Namespace: env.Namespace, Name: registryauth.PolicyConfigMapName}, &published))

	publication, err := registryauth.ParsePublication(published.Data[registryauth.PolicyKey])
	require.NoError(t, err)

	return publication
}

// executeRegistryAuth runs the operations planRegistryAuth returned.
func executeRegistryAuth(t *testing.T, env *component.Env, operations []component.Operation) {
	t.Helper()

	plan := component.NewPlan()
	plan.Add(operations...)

	executed, err := env.Execute(t.Context(), plan)
	require.NoError(t, err)
	require.NoError(t, executed.Err())
}

func TestRegistryAuthPublishesTheManagedPolicyOnce(t *testing.T) {
	source := authSource("")
	cfg := desiredPolicy(t, source)
	env := testEnv(t, source, registryAuthFlexNode("flex-a", nil, ""))

	operations, result, err := planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.Len(t, operations, 1, "one ConfigMap write delivers the policy to every node")
	require.Equal(t, component.OpApply, operations[0].Kind)
	require.Equal(t, registryauth.PolicyConfigMapName, operations[0].Object.GetName())
	require.Equal(t, env.Namespace, operations[0].Object.GetNamespace())
	require.False(t, result.Ready, "the node has not reported the policy yet")
	require.Equal(t, "RegistryAuthInstalling", result.Reason)

	executeRegistryAuth(t, env, operations)
	require.Equal(t, cfg.PolicyID(), readPublication(t, env).Policy.PolicyID())

	// Every node watches the publication, so an unchanged policy is not
	// written again.
	operations, _, err = planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.Empty(t, operations)
}

func TestRegistryAuthReadyWhenNodesReportTheDesiredPolicy(t *testing.T) {
	source := authSource("")
	cfg := desiredPolicy(t, source)
	env := testEnv(t, source, publishedPolicy(t, cfg),
		registryAuthFlexNode("flex-a", reported(cfg.PolicyID(), registryauth.StateConfigured), ""))

	operations, result, err := planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.Empty(t, operations)
	require.True(t, result.Ready, result.Message)
	require.Equal(t, component.ReasonReconciled, result.Reason)
	require.Contains(t, result.Message, "verified on 1 node(s)")
}

func TestRegistryAuthFailedWhenANodeSpendsItsRestartBudget(t *testing.T) {
	source := authSource("")
	cfg := desiredPolicy(t, source)
	env := testEnv(t, source, publishedPolicy(t, cfg),
		registryAuthFlexNode("flex-a", reported(cfg.PolicyID(), registryauth.StateConfigured), ""),
		registryAuthFlexNode("flex-b", reported(cfg.PolicyID(), registryauth.StateFailed), "kubelet did not become healthy"))

	_, result, err := planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.False(t, result.Ready)
	require.Equal(t, "RegistryAuthFailed", result.Reason)
	require.Contains(t, result.Message, "1 node(s) failed")
	require.Contains(t, result.Message, "first: flex-b: kubelet did not become healthy")
}

// A node that has not converged on the published policy keeps the component
// installing, and the message names the first such node and why.
func TestRegistryAuthInstallingNamesTheFirstUnconvergedNode(t *testing.T) {
	source := authSource("")
	cfg := desiredPolicy(t, source)

	for name, tc := range map[string]struct {
		reported map[string]string
		message  string
		want     string
	}{
		"not reported": {
			want: "flex-a has not reported; managed registry auth needs a node agent with Unbounded registry-auth support",
		},
		// A failure for an earlier policy says nothing about the current one.
		"failed an earlier policy": {
			reported: reported("0123456789abcdef", registryauth.StateFailed), message: "budget exhausted",
			want: "flex-a still reports registry-auth policy 0123456789abcdef",
		},
		"retrying": {
			reported: reported(cfg.PolicyID(), registryauth.StatePending), message: "proxy CA is not installed yet",
			want: "flex-a: proxy CA is not installed yet",
		},
	} {
		t.Run(name, func(t *testing.T) {
			env := testEnv(t, source, publishedPolicy(t, cfg),
				registryAuthFlexNode("flex-a", tc.reported, tc.message),
				registryAuthFlexNode("flex-b", reported(cfg.PolicyID(), registryauth.StateConfigured), ""))

			_, result, err := planRegistryAuth(t.Context(), env, nil)
			require.NoError(t, err)
			require.False(t, result.Ready)
			require.Equal(t, "RegistryAuthInstalling", result.Reason)
			require.Contains(t, result.Message, "1 of 2 node(s)")
			require.Contains(t, result.Message, "first: "+tc.want)
		})
	}
}

// Nodes read a missing publication as the external policy, so an installation
// that never enables managed authentication writes nothing, and its nodes need
// no labels to be ready.
func TestRegistryAuthExternalWithoutPublicationWritesNothing(t *testing.T) {
	env := testEnv(t, authSource("mode: external"), registryAuthFlexNode("flex-a", nil, ""))

	operations, result, err := planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.Empty(t, operations)
	require.True(t, result.Ready, result.Message)
	require.Contains(t, result.Message, "externally managed")
}

func TestRegistryAuthExternalReplacesAManagedPublication(t *testing.T) {
	managed := desiredPolicy(t, authSource(""))
	env := testEnv(t, authSource("mode: external"), publishedPolicy(t, managed),
		registryAuthFlexNode("flex-a", reported(managed.PolicyID(), registryauth.StateConfigured), ""))

	operations, result, err := planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.Len(t, operations, 1)
	require.False(t, result.Ready, "the node still runs the managed provider")
	require.Equal(t, "RegistryAuthInstalling", result.Reason)

	executeRegistryAuth(t, env, operations)
	require.Equal(t, registryauth.ExternalPolicyID, readPublication(t, env).Policy.PolicyID())

	// The agent removed the managed provider and, with it, its labels.
	var node corev1.Node
	require.NoError(t, env.Client.Get(t.Context(), client.ObjectKey{Name: "flex-a"}, &node))
	delete(node.Labels, registryauth.PolicyLabel)
	delete(node.Labels, registryauth.StateLabel)
	require.NoError(t, env.Client.Update(t.Context(), &node))

	operations, result, err = planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.Empty(t, operations)
	require.True(t, result.Ready, result.Message)
	require.Contains(t, result.Message, "removed on 1 node(s)")
}

// Node agents read the policy from the default namespace only, so an operator
// elsewhere reports that it cannot deliver a managed policy instead of
// publishing one no node reads.
func TestRegistryAuthManagedPolicyNeedsTheDefaultNamespace(t *testing.T) {
	source := authSource("")
	source.Namespace = "custom-system"
	env := testEnv(t, source, registryAuthFlexNode("flex-a", nil, ""))
	env.Namespace = source.Namespace

	operations, result, err := planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.Empty(t, operations)
	require.False(t, result.Ready)
	require.Equal(t, "RegistryAuthNamespace", result.Reason)
	require.Contains(t, result.Message, "needs the operator in namespace "+registryauth.PolicyNamespace)
}

func TestRegistryAuthRetiresLegacyInstaller(t *testing.T) {
	source := authSource("mode: external")
	node := registryAuthFlexNode("flex-a", nil, "")
	legacyDaemonSet := &appsv1.DaemonSet{ObjectMeta: ownedAuthMetadata()}
	legacyAccount := &corev1.ServiceAccount{ObjectMeta: ownedAuthMetadata()}
	legacyMarker := &corev1.ConfigMap{ObjectMeta: ownedAuthMetadata()}
	env := testEnv(t, source, node, legacyDaemonSet, legacyAccount, legacyMarker)

	operations, result, err := planRegistryAuth(t.Context(), env, nil)
	require.NoError(t, err)
	require.True(t, result.Ready)

	// The owned legacy objects are retired (deleted).
	kinds := map[string]bool{}

	for _, op := range operations {
		if op.Kind == component.OpDelete {
			kinds[op.Object.GetKind()] = true
		}
	}

	require.True(t, kinds["DaemonSet"], "the legacy installer DaemonSet is retired")
	require.True(t, kinds["ServiceAccount"], "the legacy ServiceAccount is retired")
	require.True(t, kinds["ConfigMap"], "the legacy ConfigMap marker is retired")
}

func TestRegistryAuthNoFlexNodesIsReady(t *testing.T) {
	t.Run("external", func(t *testing.T) {
		operations, result, err := planRegistryAuth(t.Context(), testEnv(t, authSource("mode: external")), nil)
		require.NoError(t, err)
		require.Empty(t, operations)
		require.True(t, result.Ready)
		require.Contains(t, result.Message, "no Linux AKS Flex nodes currently require registry-auth reconciliation")
	})

	// The policy is still published, for the nodes that join later.
	t.Run("managed", func(t *testing.T) {
		operations, result, err := planRegistryAuth(t.Context(), testEnv(t, authSource("")), nil)
		require.NoError(t, err)
		require.Len(t, operations, 1)
		require.True(t, result.Ready)
		require.Contains(t, result.Message, "no Linux AKS Flex nodes are present")
	})
}

// The fleet pass runs only when a node joins, leaves, or reports a new
// registry-auth state, never on a heartbeat.
func TestRegistryAuthNodePredicateReactsToMembershipAndReportedState(t *testing.T) {
	p := registryAuthNodePredicate()
	flex := registryAuthFlexNode("flex-a", reported("0123456789abcdef", registryauth.StatePending), "waiting")
	old := &metav1.PartialObjectMetadata{ObjectMeta: flex.ObjectMeta}

	heartbeat := old.DeepCopy()
	heartbeat.ResourceVersion = "2"
	heartbeat.Labels["unrelated"] = "changed"
	require.False(t, p.Update(event.UpdateEvent{ObjectOld: old, ObjectNew: heartbeat}))

	for name, change := range map[string]func(*metav1.PartialObjectMetadata){
		"policy": func(n *metav1.PartialObjectMetadata) { n.Labels[registryauth.PolicyLabel] = "fedcba9876543210" },
		"state": func(n *metav1.PartialObjectMetadata) {
			n.Labels[registryauth.StateLabel] = string(registryauth.StateConfigured)
		},
		"message": func(n *metav1.PartialObjectMetadata) { delete(n.Annotations, registryauth.MessageAnnotation) },
		"leaves":  func(n *metav1.PartialObjectMetadata) { delete(n.Labels, registryauth.FlexNodeLabel) },
		"deleting": func(n *metav1.PartialObjectMetadata) {
			now := metav1.Now()
			n.DeletionTimestamp = &now
		},
	} {
		changed := old.DeepCopy()
		change(changed)
		require.True(t, p.Update(event.UpdateEvent{ObjectOld: old, ObjectNew: changed}), name)
	}

	require.True(t, p.Create(event.CreateEvent{Object: old}))
	require.True(t, p.Delete(event.DeleteEvent{Object: old}))

	other := old.DeepCopy()
	delete(other.Labels, registryauth.FlexNodeLabel)

	otherChanged := other.DeepCopy()
	otherChanged.Labels[registryauth.StateLabel] = string(registryauth.StateConfigured)

	require.False(t, p.Create(event.CreateEvent{Object: other}), "a node outside the fleet is ignored")
	require.False(t, p.Update(event.UpdateEvent{ObjectOld: other, ObjectNew: otherChanged}))
}

// TestRegistryAuthNodeEventsCoalesceReportedState verifies that a node joining
// the fleet runs a pass at once, while many reported-state changes share one
// pass after the coalescing delay. Virtual time keeps the burst inside one window.
func TestRegistryAuthNodeEventsCoalesceReportedState(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		const coalesce = 50 * time.Millisecond

		h := registryAuthNodeHandler(coalesce)

		q := workqueue.NewTypedRateLimitingQueue(workqueue.DefaultTypedControllerRateLimiter[ctrl.Request]())
		defer q.ShutDown()

		for i := range 1000 {
			old := registryAuthFlexNode("flex-a", reported("0123456789abcdef", registryauth.StatePending), fmt.Sprint(i))
			newer := registryAuthFlexNode("flex-a", reported("0123456789abcdef", registryauth.StatePending), fmt.Sprint(i+1))
			h.Update(t.Context(), event.UpdateEvent{ObjectOld: old, ObjectNew: newer}, q)
		}

		synctest.Wait()
		require.Zero(t, q.Len(), "reported-state changes must wait for the coalescing delay")

		time.Sleep(coalesce - time.Nanosecond)
		synctest.Wait()
		require.Zero(t, q.Len(), "reported-state changes must wait for the full coalescing delay")

		time.Sleep(time.Nanosecond)
		synctest.Wait()
		require.Equal(t, 1, q.Len())

		key, shutdown := q.Get()
		require.False(t, shutdown)
		q.Done(key)
		time.Sleep(2 * coalesce)
		synctest.Wait()
		require.Zero(t, q.Len(), "the coalesced changes must share one pass")

		joined := registryAuthFlexNode("flex-b", nil, "")
		left := joined.DeepCopy()
		left.Labels = nil
		h.Update(t.Context(), event.UpdateEvent{ObjectOld: left, ObjectNew: joined}, q)
		require.Equal(t, 1, q.Len(), "a node joining the fleet must run a pass at once")
	})
}

func TestExternalCleanupRevokesOnlyOwnedIdentityUseBinding(t *testing.T) {
	for _, owned := range []bool{false, true} {
		t.Run(fmt.Sprint(owned), func(t *testing.T) {
			binding := &rbacv1.ClusterRoleBinding{ObjectMeta: metav1.ObjectMeta{Name: registryauth.IdentityRoleName}}
			if owned {
				binding.Labels = map[string]string{"app.kubernetes.io/managed-by": acrAttachManagerForTest, "unbounded-cloud.io/namespace": component.DefaultNamespace}
			}

			env := testEnv(t, authSource("mode: external"), &appsv1.DaemonSet{ObjectMeta: ownedAuthMetadata()})
			require.NoError(t, rbacv1.AddToScheme(env.Client.Scheme()))
			require.NoError(t, env.Client.Create(t.Context(), binding))

			operations, err := planRegistryAuthAudience(t.Context(), env, registryauth.Config{Mode: registryauth.ExternalMode})
			if !owned {
				require.ErrorContains(t, err, "unowned")
				return
			}

			require.NoError(t, err)
			require.Equal(t, component.OpDelete, operations[0].Kind)
			require.Equal(t, "ClusterRoleBinding", operations[0].Object.GetKind())
			require.Equal(t, registryauth.IdentityRoleName, operations[0].Object.GetName())
		})
	}
}

const acrAttachManagerForTest = "unbounded-acr-attach"

func ownedAuthMetadata() metav1.ObjectMeta {
	return metav1.ObjectMeta{
		Name: registryAuthName, Namespace: component.DefaultNamespace, UID: "owned-installer",
		Labels: map[string]string{"app.kubernetes.io/name": registryAuthName, "app.kubernetes.io/managed-by": installationManagerOperator},
	}
}

// countingClient wraps a client.Client and counts Get and List calls, so a
// 10k-node test can assert the registry-auth plan reads the same objects
// whatever the fleet size.
type countingClient struct {
	client.Client
	gets  int
	lists int
}

func (c *countingClient) Get(ctx context.Context, key client.ObjectKey, obj client.Object, opts ...client.GetOption) error {
	c.gets++

	return c.Client.Get(ctx, key, obj, opts...)
}

func (c *countingClient) List(ctx context.Context, list client.ObjectList, opts ...client.ListOption) error {
	c.lists++

	return c.Client.List(ctx, list, opts...)
}

// TestRegistryAuthBoundedAt10kNodes asserts the 10k-node contract: one
// ConfigMap write delivers a policy to the whole fleet, with kubelet restarts
// spread over the longest window, and a converged fleet costs no writes and
// the same reads as a single node, because readiness comes from the cached
// Node labels rather than a read per node.
func TestRegistryAuthBoundedAt10kNodes(t *testing.T) {
	const nodes = 10_000

	source := authSource("")
	cfg := desiredPolicy(t, source)

	// converged publishes the policy to a fleet whose nodes already report it,
	// so the plans that follow differ only in the fleet size.
	converged := func(t *testing.T, size int) *component.Env {
		t.Helper()

		env := testEnv(t, source)

		for i := range size {
			node := registryAuthFlexNode(fmt.Sprintf("flex-%05d", i), reported(cfg.PolicyID(), registryauth.StateConfigured), "")
			require.NoError(t, env.Client.Create(t.Context(), node))
		}

		operations, _, err := planRegistryAuth(t.Context(), env, nil)
		require.NoError(t, err)
		require.Len(t, operations, 1, "one ConfigMap write delivers the policy to every node")
		executeRegistryAuth(t, env, operations)

		return env
	}

	reads := func(t *testing.T, env *component.Env) (int, int) {
		t.Helper()

		reader := &countingClient{Client: env.Client}
		env.Client = reader

		operations, result, err := planRegistryAuth(t.Context(), env, nil)
		require.NoError(t, err)
		require.Empty(t, operations, "a converged fleet costs no writes")
		require.True(t, result.Ready, result.Message)

		return reader.gets, reader.lists
	}

	fleet := converged(t, nodes)
	require.Equal(t, int64(registryauth.MaxRestartWindow/time.Second), readPublication(t, fleet).RestartWindowSeconds,
		"restarts are spread over the longest window")

	fleetGets, fleetLists := reads(t, fleet)
	singleGets, singleLists := reads(t, converged(t, 1))
	require.Equal(t, singleGets, fleetGets, "no read per node")
	require.Equal(t, singleLists, fleetLists, "no read per node")
	require.Equal(t, 1, fleetLists, "one cached List of the Flex nodes")
}

func TestInvalidAuthPolicyStopsPlanning(t *testing.T) {
	env := testEnv(t, authSource("mode: unsupported"))
	plan, _, err := (Component{}).Plan(t.Context(), env, []unboundedv1alpha3.Site{*siteWithGantry("flex", nil)})
	require.ErrorContains(t, err, "mode must")
	require.Nil(t, plan)
}

func TestRegistryAuthAudienceIsLimitedToLinuxFlexNodeUsers(t *testing.T) {
	node := func(name, os, pool string) *corev1.Node {
		return &corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: name, Labels: map[string]string{
			"kubernetes.io/os": os, registryauth.FlexNodeLabel: pool,
		}}}
	}
	flex := node("flex-a", "linux", registryauth.FlexNodeValue)
	env := testEnv(t, flex, node("native", "linux", "VirtualMachineScaleSets"),
		node("windows", "windows", registryauth.FlexNodeValue))
	cfg := registryauth.Config{Mode: registryauth.IdentityBindingMode, Audience: "api://AKSIdentityBinding"}
	check := func(expected ...string) {
		t.Helper()
		operations, err := planRegistryAuthAudience(t.Context(), env, cfg)
		require.NoError(t, err)
		storeAudienceOperations(t, env, operations)
		assignments := audienceAssignments(t, env)
		require.Len(t, assignments, len(expected))

		for _, name := range expected {
			require.Contains(t, assignments, name)
		}
	}
	check("system:node:flex-a")

	var role rbacv1.ClusterRole
	require.NoError(t, env.Client.Get(t.Context(), client.ObjectKey{Name: registryAuthAudienceName}, &role))
	require.Len(t, role.Rules, 1)
	require.Equal(t, []string{cfg.Audience}, role.Rules[0].Resources)

	future := node("flex-b", "linux", registryauth.FlexNodeValue)
	require.NoError(t, env.Client.Create(t.Context(), future))
	check("system:node:flex-a", "system:node:flex-b")

	flex.Labels[registryauth.FlexNodeLabel] = "VirtualMachineScaleSets"
	require.NoError(t, env.Client.Update(t.Context(), flex))
	check("system:node:flex-b")
	require.NoError(t, env.Client.Delete(t.Context(), future))
	check()
}

func TestRegistryAuthAudienceOwnershipAndRevocation(t *testing.T) {
	cfg := registryauth.Config{Mode: registryauth.IdentityBindingMode, Audience: "api://AKSIdentityBinding"}

	for _, foreign := range []bool{false, true} {
		t.Run(fmt.Sprint(foreign), func(t *testing.T) {
			env := testEnv(t)
			operations, err := planRegistryAuthAudience(t.Context(), env, cfg)
			require.NoError(t, err)

			for _, op := range operations {
				object := op.Object.DeepCopy()
				if foreign {
					object.SetLabels(nil)
				}

				object.SetUID("existing-audience")
				require.NoError(t, env.Client.Create(t.Context(), object))
			}

			changed := cfg
			changed.Audience += "-changed"

			operations, err = planRegistryAuthAudience(t.Context(), env, changed)
			if foreign {
				require.ErrorContains(t, err, "unowned registry-auth")
			} else {
				require.NoError(t, err)
				require.Len(t, operations, 1)

				for _, op := range operations {
					require.Equal(t, component.OpApply, op.Kind)
					require.Equal(t, "existing-audience", string(op.Object.GetUID()))
					require.NotEmpty(t, op.Object.GetResourceVersion())
				}
			}

			operations, err = planRegistryAuthAudience(t.Context(), env, registryauth.Config{Mode: registryauth.ExternalMode})
			require.NoError(t, err)

			if foreign {
				require.Empty(t, operations)
			} else {
				require.Len(t, operations, 2)

				for _, op := range operations {
					require.Equal(t, component.OpDelete, op.Kind)
					require.Equal(t, "existing-audience", string(op.Object.GetUID()))
					require.NotEmpty(t, op.Object.GetResourceVersion())
				}
			}
		})
	}
}
