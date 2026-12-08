// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package gantry

import (
	"context"
	"encoding/json"
	"fmt"
	"sort"
	"sync/atomic"
	"time"

	appsv1 "k8s.io/api/apps/v1"
	coordinationv1 "k8s.io/api/coordination/v1"
	corev1 "k8s.io/api/core/v1"
	rbacv1 "k8s.io/api/rbac/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/util/workqueue"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/handler"
	"sigs.k8s.io/controller-runtime/pkg/predicate"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	gantrymanifests "github.com/Azure/unbounded/deploy/gantry"
	"github.com/Azure/unbounded/internal/registryauth"
)

const (
	registryAuthName         = "gantry-acr-auth"
	registryAuthHash         = "unbounded-cloud.io/registry-auth-config-hash"
	registryAuthAudienceName = "gantry-acr-kubelet-token-audience"
)

// registryAuthStatusCoalesce is how long the operator gathers registry-auth
// status changes on Nodes into one pass. A rollout across 10,000 nodes reports
// about 17 changes a second; each would otherwise run every component.
const registryAuthStatusCoalesce = 10 * time.Second

// registryAuthNodeHandler enqueues the singleton request for the Node events
// registryAuthNodePredicate admits. A node joining or leaving the fleet changes
// the audience grant and the restart window, so it runs a pass at once; a
// change in a node's reported state waits up to coalesce, and the changes that
// arrive meanwhile share that pass.
func registryAuthNodeHandler(coalesce time.Duration) handler.TypedEventHandler[client.Object, ctrl.Request] {
	request := ctrl.Request{NamespacedName: client.ObjectKey{Name: component.SingletonRequestName}}

	return handler.TypedFuncs[client.Object, ctrl.Request]{
		CreateFunc: func(_ context.Context, _ event.CreateEvent, q workqueue.TypedRateLimitingInterface[ctrl.Request]) {
			q.Add(request)
		},
		DeleteFunc: func(_ context.Context, _ event.DeleteEvent, q workqueue.TypedRateLimitingInterface[ctrl.Request]) {
			q.Add(request)
		},
		GenericFunc: func(_ context.Context, _ event.GenericEvent, q workqueue.TypedRateLimitingInterface[ctrl.Request]) {
			q.Add(request)
		},
		UpdateFunc: func(_ context.Context, ev event.UpdateEvent, q workqueue.TypedRateLimitingInterface[ctrl.Request]) {
			if registryAuthEligibleNode(ev.ObjectOld) != registryAuthEligibleNode(ev.ObjectNew) {
				q.Add(request)

				return
			}

			q.AddAfter(request, coalesce)
		},
	}
}

// legacyRetirement remembers that the legacy per-node installer's objects are
// gone, so later passes stop reading them from the API server. Nil remembers
// nothing.
type legacyRetirement struct {
	done atomic.Bool
}

// registryAuthNodePredicate enqueues a gantry re-reconcile when a Linux AKS Flex
// node joins or leaves the fleet, or reports a new registry-auth state in its
// labels. A heartbeat or any other update on an eligible node does not enqueue
// the singleton fleet pass, which at 10,000 nodes would otherwise run on every
// heartbeat. The watch is metadata-only, so the operator never caches full
// Node objects.
func registryAuthNodePredicate() predicate.Predicate {
	eligible := func(obj client.Object) bool {
		return obj != nil && registryAuthEligibleNode(obj)
	}

	return predicate.Funcs{
		CreateFunc:  func(ev event.CreateEvent) bool { return eligible(ev.Object) },
		DeleteFunc:  func(ev event.DeleteEvent) bool { return eligible(ev.Object) },
		GenericFunc: func(ev event.GenericEvent) bool { return eligible(ev.Object) },
		UpdateFunc: func(ev event.UpdateEvent) bool {
			if eligible(ev.ObjectOld) != eligible(ev.ObjectNew) {
				return true
			}

			return eligible(ev.ObjectNew) && registryAuthStatusChanged(ev.ObjectOld, ev.ObjectNew)
		},
	}
}

// registryAuthStatusChanged reports whether a node's registry-auth labels or
// message changed.
func registryAuthStatusChanged(oldNode, newNode client.Object) bool {
	for _, key := range []string{registryauth.PolicyLabel, registryauth.StateLabel} {
		if oldNode.GetLabels()[key] != newNode.GetLabels()[key] {
			return true
		}
	}

	return oldNode.GetAnnotations()[registryauth.MessageAnnotation] != newNode.GetAnnotations()[registryauth.MessageAnnotation]
}

// planRegistryAuth publishes the node policy that the agent on every Linux AKS
// Flex node watches, and reads the agents' results back from the registry-auth
// labels on the cached Flex nodes. Delivery costs one ConfigMap write per policy
// change and readiness costs no API calls, whatever the fleet size. The legacy
// gantry-acr-auth DaemonSet that installed the provider per node is retired.
func planRegistryAuth(ctx context.Context, env *component.Env, legacy *legacyRetirement) ([]component.Operation, *component.Result, error) {
	var source corev1.ConfigMap
	if err := env.Client.Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: configName}, &source); apierrors.IsNotFound(err) {
		defaultConfig, err := env.DefaultConfigMap(gantrymanifests.Manifests, configName, "gantry")
		if err != nil {
			return nil, nil, err
		}

		source = *defaultConfig
	} else if err != nil {
		return nil, nil, err
	}

	cfg, err := registryauth.Derive(source.Data["config.yaml"], source.Data[registryauth.ConfigKey])
	if err != nil {
		return nil, nil, err
	}

	// Retire the legacy per-node installer DaemonSet (and its ServiceAccount)
	// once the agent path owns the configuration. The legacy ConfigMap marker
	// and its RBAC/Lease are cleaned up alongside. Once a pass finds none to
	// delete, later passes skip the reads.
	var cleanup []component.Operation
	if legacy == nil || !legacy.done.Load() {
		cleanup, err = planRetireLegacyRegistryAuth(ctx, env)
		if err != nil {
			return nil, nil, err
		}

		if legacy != nil && len(cleanup) == 0 {
			legacy.done.Store(true)
		}
	}

	// Node agents have no setting for the operator's namespace, so they read
	// the policy from the default one, and a managed policy published anywhere
	// else would never reach them.
	policyID := cfg.PolicyID()
	if policyID != registryauth.ExternalPolicyID && env.Namespace != registryauth.PolicyNamespace {
		res := component.NotReady("RegistryAuthNamespace", fmt.Sprintf(
			"managed registry auth needs the operator in namespace %s, where node agents read the policy; it runs in %s",
			registryauth.PolicyNamespace, env.Namespace))

		return cleanup, &res, nil
	}

	nodes, err := eligibleFlexNodes(ctx, env)
	if err != nil {
		return nil, nil, err
	}

	operations, err := planRegistryAuthPublication(ctx, env, cfg, len(nodes))
	if err != nil {
		return nil, nil, err
	}

	return append(operations, cleanup...), registryAuthResult(nodes, policyID), nil
}

// planRegistryAuthPublication publishes cfg as the node policy when its PolicyID
// differs from the published one, with a restart window sized to the fleet.
// Republishing an unchanged policy would restart nothing but would wake every
// node, so it is skipped. The external policy is published only to replace a
// managed one: nodes treat a missing policy as external, so an installation
// that never enables managed authentication writes nothing.
func planRegistryAuthPublication(ctx context.Context, env *component.Env, cfg registryauth.Config, nodes int) ([]component.Operation, error) {
	var current corev1.ConfigMap

	err := env.Client.Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: registryauth.PolicyConfigMapName}, &current)

	switch {
	case apierrors.IsNotFound(err):
		if cfg.PolicyID() == registryauth.ExternalPolicyID {
			return nil, nil
		}
	case err != nil:
		return nil, fmt.Errorf("read published node policy: %w", err)
	default:
		published, err := registryauth.ParsePublication(current.Data[registryauth.PolicyKey])
		if err == nil && published.PolicyID == cfg.PolicyID() {
			return nil, nil
		}
	}

	data, err := json.Marshal(registryauth.NewPublication(cfg, time.Now().UTC().Truncate(time.Second), nodes))
	if err != nil {
		return nil, fmt.Errorf("encode node policy: %w", err)
	}

	published := &corev1.ConfigMap{
		TypeMeta: metav1.TypeMeta{APIVersion: "v1", Kind: "ConfigMap"},
		ObjectMeta: metav1.ObjectMeta{
			Name:      registryauth.PolicyConfigMapName,
			Namespace: env.Namespace,
			Labels: map[string]string{
				"app.kubernetes.io/name": registryauth.PolicyConfigMapName, "app.kubernetes.io/managed-by": installationManagerOperator,
			},
		},
		Data: map[string]string{registryauth.PolicyKey: string(data)},
	}

	object := component.ToUnstructured(published)
	object.SetGroupVersionKind(corev1.SchemeGroupVersion.WithKind("ConfigMap"))

	return []component.Operation{{Kind: component.OpApply, Component: "gantry", Object: object}}, nil
}

// eligibleFlexNodes returns the metadata of the Linux AKS Flex nodes the
// registry-auth policy applies to, sorted by name, from the operator's
// metadata-only cache.
func eligibleFlexNodes(ctx context.Context, env *component.Env) ([]metav1.PartialObjectMetadata, error) {
	nodes := metav1.PartialObjectMetadataList{TypeMeta: metav1.TypeMeta{APIVersion: "v1", Kind: "NodeList"}}
	if err := env.Client.List(ctx, &nodes, client.MatchingLabels(RegistryAuthNodeSelector())); err != nil {
		return nil, fmt.Errorf("read cached Linux Flex membership: %w", err)
	}

	eligible := make([]metav1.PartialObjectMetadata, 0, len(nodes.Items))
	for i := range nodes.Items {
		if registryAuthEligibleNode(&nodes.Items[i]) {
			eligible = append(eligible, nodes.Items[i])
		}
	}

	sort.Slice(eligible, func(i, j int) bool { return eligible[i].Name < eligible[j].Name })

	return eligible, nil
}

// registryAuthResult folds the registry-auth labels the agents report on their
// Nodes into a component Result for the policy with this PolicyID. A node that
// spent its restart budget makes it RegistryAuthFailed; a node that has not
// applied the policy yet, or is retrying, makes it RegistryAuthInstalling. Under
// a managed policy a node without labels has not reported, which includes a
// node whose agent cannot apply the policy; under the external policy it has
// nothing to undo.
func registryAuthResult(nodes []metav1.PartialObjectMetadata, policyID string) *component.Result {
	external := policyID == registryauth.ExternalPolicyID

	if len(nodes) == 0 {
		message := "no Linux AKS Flex nodes currently require registry-auth reconciliation; private pulls are unverified"
		if !external {
			message = "managed ACR authentication is enabled but no Linux AKS Flex nodes are present"
		}

		return &component.Result{Ready: true, Reason: component.ReasonReconciled, Message: message}
	}

	var (
		failed, converging           int
		firstFailed, firstConverging string
	)

	for i := range nodes {
		node := &nodes[i]

		switch registryauth.NodeOutcome(node.Labels, policyID) {
		case registryauth.Failed:
			if failed == 0 {
				firstFailed = fmt.Sprintf("%s: %s", node.Name, node.Annotations[registryauth.MessageAnnotation])
			}

			failed++
		case registryauth.Converging:
			if converging == 0 {
				firstConverging = registryauth.ConvergingDetail(node.Name, node.Labels, node.Annotations, policyID)
			}

			converging++
		case registryauth.Converged:
		}
	}

	if failed > 0 {
		res := component.NotReady("RegistryAuthFailed", fmt.Sprintf("%d node(s) failed to configure the kubelet credential provider; first: %s", failed, firstFailed))

		return &res
	}

	if converging > 0 {
		res := component.NotReady("RegistryAuthInstalling", fmt.Sprintf("%d of %d node(s) have not applied the registry-auth policy yet; first: %s", converging, len(nodes), firstConverging))

		return &res
	}

	if !external {
		return &component.Result{Ready: true, Reason: component.ReasonReconciled, Message: fmt.Sprintf("managed ACR credential provider configured and verified on %d node(s); private pulls and Gantry acceleration remain unverified", len(nodes))}
	}

	return &component.Result{Ready: true, Reason: component.ReasonReconciled, Message: fmt.Sprintf("operator-owned node authentication removed on %d node(s); registry authentication is externally managed", len(nodes))}
}

// planRetireLegacyRegistryAuth deletes the operator-owned objects from the old
// per-node installer: the gantry-acr-auth DaemonSet and ServiceAccount, the
// legacy ConfigMap migration marker, and the marker's Role/RoleBinding/Lease.
// Each object is deleted only when the operator owns it, so an unrelated object
// at the same name is never touched. Absence of any object is success.
func planRetireLegacyRegistryAuth(ctx context.Context, env *component.Env) ([]component.Operation, error) {
	objects := []client.Object{
		&appsv1.DaemonSet{TypeMeta: metav1.TypeMeta{APIVersion: appsv1.SchemeGroupVersion.String(), Kind: "DaemonSet"}, ObjectMeta: metav1.ObjectMeta{Name: registryAuthName, Namespace: env.Namespace}},
		&corev1.ServiceAccount{TypeMeta: metav1.TypeMeta{APIVersion: "v1", Kind: "ServiceAccount"}, ObjectMeta: metav1.ObjectMeta{Name: registryAuthName, Namespace: env.Namespace}},
		&rbacv1.RoleBinding{TypeMeta: metav1.TypeMeta{APIVersion: rbacv1.SchemeGroupVersion.String(), Kind: "RoleBinding"}, ObjectMeta: metav1.ObjectMeta{Name: registryAuthName, Namespace: env.Namespace}},
		&rbacv1.Role{TypeMeta: metav1.TypeMeta{APIVersion: rbacv1.SchemeGroupVersion.String(), Kind: "Role"}, ObjectMeta: metav1.ObjectMeta{Name: registryAuthName, Namespace: env.Namespace}},
		&coordinationv1.Lease{TypeMeta: metav1.TypeMeta{APIVersion: coordinationv1.SchemeGroupVersion.String(), Kind: "Lease"}, ObjectMeta: metav1.ObjectMeta{Name: "gantry-acr-auth-restart", Namespace: env.Namespace}},
		&corev1.ConfigMap{TypeMeta: metav1.TypeMeta{APIVersion: "v1", Kind: "ConfigMap"}, ObjectMeta: metav1.ObjectMeta{Name: registryAuthName, Namespace: env.Namespace}},
	}

	var (
		operations   []component.Operation
		dependencies []component.ObjectRef
	)

	for _, object := range objects {
		gvk := object.GetObjectKind().GroupVersionKind()
		if err := env.LiveReader().Get(ctx, client.ObjectKeyFromObject(object), object); apierrors.IsNotFound(err) {
			continue
		} else if err != nil {
			return nil, err
		}

		if !registryAuthOwned(object) {
			continue
		}

		object.GetObjectKind().SetGroupVersionKind(gvk)
		op := component.DeleteOperation(object, "gantry", "")
		op.DependsOn = append(op.DependsOn, dependencies...)
		operations = append(operations, op)
		dependencies = append(dependencies, op.Ref())
	}

	return operations, nil
}

func registryAuthOwned(object client.Object) bool {
	return object.GetLabels()["app.kubernetes.io/name"] == registryAuthName &&
		object.GetLabels()["app.kubernetes.io/managed-by"] == installationManagerOperator
}
