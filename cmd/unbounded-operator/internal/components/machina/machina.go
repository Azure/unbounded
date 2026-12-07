// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package machina implements the machina controller cluster component. Machina
// is a required singleton: it is deployed whenever any Site exists and kept
// reconciled when an installation already exists.
package machina

import (
	"context"
	"errors"
	"fmt"

	admissionregistrationv1 "k8s.io/api/admissionregistration/v1"
	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	rbacv1 "k8s.io/api/rbac/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/predicate"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/unbounded-operator/confighash"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/components/metalman"
	machinamanifests "github.com/Azure/unbounded/deploy/machina"
)

const (
	configName     = "machina-config"
	controllerName = "machina-controller"

	// daemonTrustPolicyFailureDomain isolates repair of the daemon admission
	// restriction from a failed revocation of the grant it restricts. If the
	// grant cannot be deleted, the policy must still be repaired so the grant
	// that remains is constrained.
	daemonTrustPolicyFailureDomain = "daemon-trust-policy"

	ConfigHashAnnotation = "unbounded-cloud.io/machina-config-hash"
)

// Component reconciles the machina controller singleton.
type Component struct{}

// New returns the machina cluster component.
func New() component.ClusterComponent { return Component{} }

// Name implements component.ClusterComponent.
func (Component) Name() string { return "machina" }

// ConditionType implements component.ClusterComponent.
func (Component) ConditionType() string { return "MachinaReady" }

// Plan deploys the machina controller singleton whenever at least one Site
// exists and keeps an existing installation reconciled with no Sites.
func (c Component) Plan(ctx context.Context, env *component.Env, sites []unboundedv1alpha3.Site) (*component.Plan, component.Result, error) {
	if len(sites) == 0 {
		// Keep machina installed once the operator has taken ownership. Automatic
		// singleton removal is surprising and can strand related
		// controllers/RBAC; a future explicit uninstall flow should handle it.
		retained, err := resourcesExist(ctx, env)
		if err != nil {
			return nil, component.Result{}, err
		}

		if !retained {
			return nil, component.NoSites("no sites; machina retained"), nil
		}
	}

	configHash, configOp, configErr := planConfig(ctx, env)

	var objects []*unstructured.Unstructured

	if configErr == nil {
		objects, configErr = env.DecodeManifestFS(machinamanifests.Manifests, applyMutator(env.Config, configHash))
	}

	if configErr != nil {
		// A configuration failure must not leave the daemon grant unrestricted.
		// Re-plan the admission restriction and grant from a configuration-
		// independent view of the manifests, and report the configuration error
		// as a failed Result so the executor still applies the safety plan.
		safety, safetyErr := decodeDaemonTrustObjects(env)
		if safetyErr != nil {
			// The embedded manifests cannot normally fail to decode, but if
			// they do, the grant can still be revoked by name.
			return revokeDaemonMachineGrantPlan(c.Name()),
				component.Failed(errors.Join(configErr, safetyErr)), nil
		}

		return c.planObjects(ctx, env, safety, nil, configErr)
	}

	return c.planObjects(ctx, env, objects, configOp, nil)
}

// planObjects builds the machina plan. planningErr lets a caller keep the
// safety-relevant portion of a plan when the rest could not be planned: the
// caller returns it with a failed Result, not as a planning error, because a
// planning error makes the driver discard the plan and its revocations.
func (c Component) planObjects(
	ctx context.Context,
	env *component.Env,
	objects []*unstructured.Unstructured,
	configOp *component.Operation,
	planningErr error,
) (*component.Plan, component.Result, error) {
	plan := component.NewPlan()

	var dependsOn []component.ObjectRef

	if configOp != nil {
		plan.Add(*configOp)

		dependsOn = []component.ObjectRef{configOp.Ref()}
	}

	// The daemon's Machine grant is only safe while the admission policy that
	// restricts it is live and matches the desired spec. Verify before planning
	// the grant; a missing, drifted, or unreadable restriction revokes it.
	daemonAdmission := daemonTrustAdmissionObjects(objects)
	daemonRepairs, daemonVerified, verifyErr := metalman.VerifyDaemonTrustRestriction(ctx, env, daemonAdmission)

	if len(daemonAdmission) != 2 {
		daemonVerified = false

		if verifyErr == nil {
			verifyErr = fmt.Errorf("expected the daemon trust policy and binding in machina manifests, found %d admission objects", len(daemonAdmission))
		}
	}

	result := component.Reconciled()
	if err := errors.Join(planningErr, verifyErr); err != nil {
		// Keep the plan: it can contain the revocation. Returning a planning
		// error would discard it and leave the grant live.
		result = component.Failed(err)
	}

	for _, obj := range objects {
		if repair, ok := daemonRepairs[component.RefOf(obj)]; ok {
			repair.Component = c.Name()
			repair.FailureDomain = daemonTrustPolicyFailureDomain
			plan.Add(repair)

			continue
		}

		op := component.Operation{
			Kind:      component.OpApply,
			Object:    obj,
			Component: c.Name(),
		}

		if isDaemonTrustAdmission(obj) {
			op.FailureDomain = daemonTrustPolicyFailureDomain
		}

		if isDaemonMachineGrant(obj) {
			if !daemonVerified {
				plan.Add(component.DeleteOperation(obj.DeepCopy(), c.Name(), ""))

				continue
			}

			op.DependsOn = daemonTrustAdmissionRefs(daemonAdmission)
			op.RevokeOnDependencyFailure = true
		}

		if obj.GetKind() == "Deployment" && obj.GetName() == controllerName {
			op.Overridable = true
			op.DependsOn = dependsOn
		}

		plan.Add(op)
	}

	return plan, result, nil
}

// revokeDaemonMachineGrantPlan is the last-resort safety plan when the daemon
// trust manifests cannot be decoded. The grant is named by API type, so this
// does not depend on manifest decoding.
func revokeDaemonMachineGrantPlan(componentName string) *component.Plan {
	plan := component.NewPlan()
	plan.Add(component.DeleteOperation(&rbacv1.ClusterRoleBinding{
		TypeMeta: metav1.TypeMeta{
			APIVersion: "rbac.authorization.k8s.io/v1",
			Kind:       "ClusterRoleBinding",
		},
		ObjectMeta: metav1.ObjectMeta{Name: metalman.DaemonControllerMachineBindingName},
	}, componentName, ""))

	return plan
}

// decodeDaemonTrustObjects decodes only the objects needed to keep the daemon
// Machine grant fail-closed. It deliberately does not apply the config-dependent
// mutator used for the workload plan, so malformed or unreadable configuration
// cannot prevent admission repair and grant revocation.
func decodeDaemonTrustObjects(env *component.Env) ([]*unstructured.Unstructured, error) {
	objects, err := env.DecodeManifestFS(machinamanifests.Manifests, func(obj *unstructured.Unstructured) error {
		if !isDaemonTrustAdmission(obj) && !isDaemonMachineGrant(obj) {
			obj.Object = nil
		}

		return nil
	})
	if err != nil {
		return nil, err
	}

	for _, obj := range objects {
		if isDaemonMachineGrant(obj) {
			return objects, nil
		}
	}

	return nil, fmt.Errorf("daemon trust manifests do not contain ClusterRoleBinding/%s", metalman.DaemonControllerMachineBindingName)
}

func isDaemonMachineGrant(obj *unstructured.Unstructured) bool {
	return obj.GetKind() == "ClusterRoleBinding" && obj.GetName() == metalman.DaemonControllerMachineBindingName
}

// daemonTrustAdmissionObjects returns the daemon trust policy and binding from
// the rendered machina manifests. The caller checks that both are present.
func daemonTrustAdmissionObjects(objects []*unstructured.Unstructured) []*unstructured.Unstructured {
	var admission []*unstructured.Unstructured

	for _, obj := range objects {
		if isDaemonTrustAdmission(obj) {
			admission = append(admission, obj)
		}
	}

	return admission
}

func isDaemonTrustAdmission(obj *unstructured.Unstructured) bool {
	if obj.GetName() != metalman.DaemonTrustRestrictionPolicyName {
		return false
	}

	switch obj.GetKind() {
	case "ValidatingAdmissionPolicy", "ValidatingAdmissionPolicyBinding":
		return true
	default:
		return false
	}
}

func daemonTrustAdmissionRefs(objects []*unstructured.Unstructured) []component.ObjectRef {
	refs := make([]component.ObjectRef, 0, len(objects))
	for _, obj := range objects {
		refs = append(refs, component.RefOf(obj))
	}

	return refs
}

// SetupWatches reconciles machina on changes to its config payload, on
// create/delete/generation changes of its controller Deployment, and on drift
// of the admission restriction that makes the daemon Machine grant safe.
func (Component) SetupWatches(b *builder.Builder, env *component.Env) {
	// The singleton request already fans out to every Site, so enqueuing
	// the Sites as well would run one redundant pass per Site for a single
	// ConfigMap edit.
	b.Watches(&corev1.ConfigMap{}, env.RequestSingleton(),
		builder.WithPredicates(env.ManagedConfigPredicate(env.InNamespaceNamed(configName))))
	b.Watches(&appsv1.Deployment{}, env.RequestSingleton(),
		builder.WithPredicates(env.ManagedWorkloadPredicate(env.InNamespaceNamed(controllerName))))

	daemonPolicy := predicate.NewPredicateFuncs(func(obj client.Object) bool {
		return obj.GetName() == metalman.DaemonTrustRestrictionPolicyName
	})
	// The admission objects carry a generation, so status-only updates do not
	// trigger a pass.
	daemonPolicyDrift := predicate.And(daemonPolicy, predicate.GenerationChangedPredicate{})

	b.Watches(&admissionregistrationv1.ValidatingAdmissionPolicy{}, env.RequestSingleton(),
		builder.WithPredicates(daemonPolicyDrift), builder.OnlyMetadata)
	b.Watches(&admissionregistrationv1.ValidatingAdmissionPolicyBinding{}, env.RequestSingleton(),
		builder.WithPredicates(daemonPolicyDrift), builder.OnlyMetadata)
}

// EnabledFor reports whether a Site requires the machina component.
// Machina is required regardless of the deprecated per-Site setting.
func EnabledFor(_ *unboundedv1alpha3.Site) bool {
	return true
}

func resourcesExist(ctx context.Context, env *component.Env) (bool, error) {
	for _, resource := range []struct {
		name   string
		object client.Object
	}{
		{name: configName, object: &corev1.ConfigMap{}},
		{name: controllerName, object: &appsv1.Deployment{}},
	} {
		key := client.ObjectKey{Namespace: env.Namespace, Name: resource.name}
		if err := env.Client.Get(ctx, key, resource.object); err == nil {
			return true, nil
		} else if !apierrors.IsNotFound(err) {
			return false, fmt.Errorf("get retained machina resource %s/%s: %w", key.Namespace, key.Name, err)
		}
	}

	return false, nil
}

// applyMutator skips CRDs and the metalman RBAC (applied per-site by the
// metalman component), skips the separately reconciled ConfigMap, and stamps its
// exact content hash on the Deployment so every config change rolls Machina.
func applyMutator(cfg component.Config, configHash string) func(*unstructured.Unstructured) error {
	return func(obj *unstructured.Unstructured) error {
		// CRDs are installed once at operator startup, not from the reconcile
		// loop; the metalman RBAC ships in the machina manifests but is applied
		// per-site by the metalman component. Skip both here.
		if obj.GetKind() == component.CRDKind || metalman.IsSupportObject(obj) {
			obj.Object = nil

			return nil
		}

		if obj.GetKind() == "ConfigMap" && obj.GetName() == configName {
			obj.Object = nil

			return nil
		}

		if obj.GetKind() == "Deployment" && obj.GetName() == controllerName {
			if err := component.SetPodSpecImages(obj, cfg.Image("machina")); err != nil {
				return fmt.Errorf("set machina image: %w", err)
			}

			if err := unstructured.SetNestedField(obj.Object, configHash,
				"spec", "template", "metadata", "annotations", ConfigHashAnnotation); err != nil {
				return fmt.Errorf("set machina config hash annotation: %w", err)
			}
		}

		return nil
	}
}

// planConfig hashes the machina config payload and returns the operation that
// reconciles it, if one is needed.
//
// Machina is the only component that edits an existing payload: it merges the
// operator-resolved apiServerEndpoint into user-owned config content, leaving
// every other key untouched. That is a create when nothing exists and an
// optimistic-lock merge patch when something does, so a concurrent edit
// produces a conflict and the pass retries rather than clobbering.
func planConfig(ctx context.Context, env *component.Env) (string, *component.Operation, error) {
	desired, err := env.DefaultConfigMap(machinamanifests.Manifests, configName, "machina")
	if err != nil {
		return "", nil, err
	}

	key := client.ObjectKeyFromObject(desired)
	existing := &corev1.ConfigMap{}

	err = env.Client.Get(ctx, key, existing)
	if apierrors.IsNotFound(err) {
		config, mergeErr := SetAPIServerEndpoint(desired.Data["config.yaml"], env.Config.APIServerEndpoint)
		if mergeErr != nil {
			return "", nil, mergeErr
		}

		desired.Data["config.yaml"] = config

		return confighash.Sum(desired), &component.Operation{
			Kind:      component.OpCreateIfAbsent,
			Object:    component.ToUnstructured(desired),
			Component: Component{}.Name(),
		}, nil
	}

	if err != nil {
		return "", nil, fmt.Errorf("get machina config %s/%s: %w", key.Namespace, key.Name, err)
	}

	config := existing.Data["config.yaml"]

	merged, err := SetAPIServerEndpoint(config, env.Config.APIServerEndpoint)
	if err != nil {
		return "", nil, err
	}

	if merged == config {
		return confighash.Sum(existing), nil, nil
	}

	// Client.Get strips TypeMeta, so restore it before converting to
	// unstructured; the apiserver needs the GVK to route the patch.
	existing.TypeMeta = metav1.TypeMeta{APIVersion: "v1", Kind: "ConfigMap"}

	before := existing.DeepCopy()

	if existing.Data == nil {
		existing.Data = map[string]string{}
	}

	existing.Data["config.yaml"] = merged

	return confighash.Sum(existing), &component.Operation{
		Kind:      component.OpMergePatch,
		Object:    component.ToUnstructured(existing),
		Base:      component.ToUnstructured(before),
		Component: Component{}.Name(),
	}, nil
}
