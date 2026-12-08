// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package racer installs the Racer dataplane on demand from ClusterCaches.
// Every dataplane Pod runs the Racer control plane, so the operator only
// installs static objects: the DaemonSet, its identity, RBAC, admission
// policies, the webhook configuration, and empty runtime state. It holds no
// Racer keys, certificates, or authority state. The operator itself serves
// the object sidecar webhook.
package racer

import (
	"context"
	"strings"
	"time"

	admissionv1 "k8s.io/api/admissionregistration/v1"
	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/predicate"

	machinav1 "github.com/Azure/unbounded/api/machina/v1alpha3"
	racerv1 "github.com/Azure/unbounded/api/racer/v1alpha1"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	manifests "github.com/Azure/unbounded/deploy/racer"
)

// WebhookConfiguration names the MutatingWebhookConfiguration this component
// installs. The operator serves it and keeps its caBundle.
const WebhookConfiguration = "racer-object-sidecar-injector"

// ObjectImage is the racer-object sidecar image the webhook injects.
func ObjectImage(cfg component.Config) string { return cfg.Image(objectImageName) }

const (
	name                  = "racer"
	pendingRequeue        = 5 * time.Second
	reasonMigrating       = "MigratingController"
	reasonGuards          = "AdmissionGuardUnavailable"
	reasonInitializing    = "Initializing"
	reasonOriginInvalid   = "OriginInvalid"
	reasonMissingTenantID = "MissingTenantID"
)

// Component owns the Racer dataplane workloads and their inputs.
type Component struct{}

func New() component.ClusterComponent   { return Component{} }
func (Component) Name() string          { return name }
func (Component) ConditionType() string { return "RacerReady" }

func objectKey(env *component.Env, name string) client.ObjectKey {
	return client.ObjectKey{Namespace: env.Namespace, Name: name}
}

// Plan reads state. Without ClusterCaches an existing installation is retained
// and not repaired or removed, but guard containment still runs: missing or
// drifted admission policies revoke the dataplane bindings.
func (Component) Plan(ctx context.Context, env *component.Env, _ []machinav1.Site) (*component.Plan, component.Result, error) {
	caches := &racerv1.ClusterCacheList{}
	if err := env.LiveReader().List(ctx, caches, client.Limit(1)); err != nil {
		return nil, component.Result{}, err
	}

	if len(caches.Items) == 0 {
		// A retained installation keeps its grants, so its admission guards
		// are still enforced: missing or drifted policies revoke the bindings
		// and are restored. Nothing else is repaired or installed.
		policies, err := decodePolicies(env)
		if err != nil {
			return nil, component.Result{}, err
		}

		containment, err := planContainment(ctx, env, policies)
		if err != nil {
			return nil, component.Result{}, err
		}

		renamed, err := planRenamedContainment(ctx, env)
		if err != nil {
			return nil, component.Result{}, err
		}

		// Pre-rename grants retained here are guarded the same way. The rename
		// cleanup itself waits for a ClusterCache, consistent with retaining
		// the existing installation.
		if renamed != nil {
			if containment == nil {
				containment = component.NewPlan()
			}

			containment.Merge(renamed)
		}

		if containment != nil {
			return containment, component.NotReadyAfter(reasonGuards, "revoking Racer dataplane permissions until its admission policies are restored", pendingRequeue), nil
		}

		return component.NewPlan(), component.ReconciledAfter("no ClusterCache; existing Racer resources retained with admission guards enforced", time.Hour), nil
	}

	plan, done, err := planLegacy(ctx, env)
	if err != nil {
		return nil, component.Result{}, err
	}

	if !done {
		return plan, component.NotReadyAfter(reasonMigrating, "waiting for the retired racer-controller to stop", pendingRequeue), nil
	}

	policies, err := decodePolicies(env)
	if err != nil {
		return nil, component.Result{}, err
	}

	containment, err := planContainment(ctx, env, policies)
	if err != nil {
		return nil, component.Result{}, err
	}

	renamed, err := planRenamedContainment(ctx, env)
	if err != nil {
		return nil, component.Result{}, err
	}

	if renamed != nil {
		if containment == nil {
			containment = component.NewPlan()
		}

		containment.Merge(renamed)
	}

	if containment != nil {
		plan.Merge(containment)
		return plan, component.NotReadyAfter(reasonGuards, "restoring Racer admission policies before granting dataplane permissions", pendingRequeue), nil
	}

	return planInstall(ctx, env, plan, policies)
}

func planInstall(ctx context.Context, env *component.Env, plan *component.Plan, policies []*unstructured.Unstructured) (*component.Plan, component.Result, error) {
	var guards []component.ObjectRef

	for _, policy := range policies {
		op, err := ownedOperation(ctx, env, component.Operation{Kind: component.OpApply, Object: policy, Component: name})
		if err != nil {
			return nil, component.Result{}, err
		}

		guards = append(guards, op.Ref())
		plan.Add(op)
	}

	objects, err := env.DecodeManifestFiles(manifests.Manifests, []string{"rbac.yaml", "mutating-webhook.yaml"}, nil)
	if err != nil {
		return nil, component.Result{}, err
	}

	var bindings []component.ObjectRef

	for _, obj := range objects {
		op := component.Operation{Kind: component.OpApply, Object: obj, Component: name}
		if kind := obj.GetKind(); kind == "RoleBinding" || kind == "ClusterRoleBinding" {
			// Grant only after every policy is written, and revoke if one fails.
			op.DependsOn = guards
			op.RevokeOnDependencyFailure = true
		}

		op, err = ownedOperation(ctx, env, op)
		if err != nil {
			return nil, component.Result{}, err
		}

		if op.DependsOn != nil {
			bindings = append(bindings, op.Ref())
		}

		plan.Add(op)
	}

	if err := planRetiredWebhookCleanup(ctx, env, plan); err != nil {
		return nil, component.Result{}, err
	}

	recorded, err := recordedStateUID(ctx, env)
	if err != nil {
		return nil, component.Result{}, err
	}

	state, err := planControl(ctx, env, plan, recorded)
	if err != nil {
		return nil, component.Result{}, err
	}

	config, err := planDataplaneConfig(ctx, env, plan)
	if err != nil {
		return nil, component.Result{}, err
	}

	// Below-floor thread caps are raised by the dataplane, so they do not
	// fail the plan. Surface them on the component condition as a warning.
	warning := ""
	if warnings := dataplaneConfigWarnings(config.Data, false); len(warnings) != 0 {
		warning = "warning: " + strings.Join(warnings, "; ")
	}

	withWarning := func(message string) string {
		if warning == "" {
			return message
		}

		return message + "; " + warning
	}

	if state.uid == "" {
		// The DaemonSet records the state UID, so it waits for the Secret.
		return plan, component.NotReadyAfter(reasonInitializing, withWarning("creating Racer control state"), pendingRequeue), nil
	}

	if err := planDataplane(ctx, env, plan, config, state.uid, bindings); err != nil {
		return nil, component.Result{}, err
	}

	// Remove what this operator applied under the pre-rename names once the
	// new DaemonSet is observed live. A config with a UID was read live. The
	// cleanup is staged across passes and the old objects are not watched, so
	// a pending cleanup requeues shortly rather than waiting for the hourly
	// resync.
	cleaning, err := planRenamedCleanup(ctx, env, plan, config.UID != "")
	if err != nil {
		return nil, component.Result{}, err
	}

	cutover, err := planCutover(ctx, env, plan)
	if err != nil {
		return nil, component.Result{}, err
	}

	out, result, err := planInstallResult(ctx, env, plan, cleaning, withWarning)
	if cutover && err == nil && result.RequeueAfter > pendingRequeue {
		// Pods are not watched, so the cutover is re-checked soon.
		result.RequeueAfter = pendingRequeue
		if result.Ready {
			result.Message = "Racer dataplane installation reconciled; replacing dataplane Pods of an earlier protocol epoch"
		}
	}

	return out, result, err
}

// planInstallResult adds the origin plan and reports the installation result.
func planInstallResult(ctx context.Context, env *component.Env, plan *component.Plan, cleaning bool, withWarning func(string) string) (*component.Plan, component.Result, error) {
	invalid, originsWaiting, err := planOrigins(ctx, env, plan)
	if err != nil {
		return nil, component.Result{}, err
	}

	if len(invalid) != 0 {
		return plan, invalidOriginsResult(invalid, withWarning), nil
	}

	oversized, err := oversizedPools(ctx, env)
	if err != nil {
		return nil, component.Result{}, err
	}

	if len(oversized) != 0 {
		return plan, component.NotReadyAfter(reasonPoolTooLarge, poolTooLargeMessage(oversized), time.Minute), nil
	}

	if originsWaiting {
		// Legacy origin DaemonSets stay until every dataplane Pod reads
		// origins in-process; their workloads are watched, but the rollout
		// is re-checked soon regardless.
		return plan, component.ReconciledAfter(withWarning("Racer dataplane installation reconciled; waiting for the dataplane rollout before removing legacy origin DaemonSets"), pendingRequeue), nil
	}

	if cleaning {
		// The new installation is in place; only pre-rename leftovers remain,
		// so this stays ready and just re-checks soon.
		return plan, component.ReconciledAfter(withWarning("Racer dataplane installation reconciled; removing pre-rename objects"), pendingRequeue), nil
	}

	return plan, component.ReconciledAfter(withWarning("Racer dataplane installation reconciled"), time.Hour), nil
}

// invalidOriginsResult reports every unservable cache. A cache that only
// lacks tenantID gets its own reason; any other origin error uses the
// general origin reason. The returned plan still carries the dataplane
// operations, so valid caches keep converging.
func invalidOriginsResult(invalid []invalidOrigin, withWarning func(string) string) component.Result {
	reason := reasonMissingTenantID
	details := make([]string, 0, len(invalid))

	for _, inv := range invalid {
		if inv.reason != reasonMissingTenantID {
			reason = reasonOriginInvalid
		}

		details = append(details, inv.String())
	}

	return component.NotReadyAfter(reason, withWarning("Racer origins invalid for ClusterCache "+strings.Join(details, "; ")), time.Minute)
}

func (Component) SetupWatches(b *builder.Builder, env *component.Env) {
	b.Watches(&admissionv1.ValidatingAdmissionPolicy{}, env.RequestSingleton(), builder.WithPredicates(guardPredicate()))
	b.Watches(&admissionv1.ValidatingAdmissionPolicyBinding{}, env.RequestSingleton(), builder.WithPredicates(guardPredicate()))
	b.Watches(&admissionv1.MutatingWebhookConfiguration{}, env.RequestSingleton(), builder.WithPredicates(predicate.NewPredicateFuncs(func(obj client.Object) bool { return obj.GetName() == WebhookConfiguration })))
	b.Watches(&racerv1.ClusterCache{}, env.RequestSingleton(), builder.WithPredicates(clusterCachePredicate()))
	b.Watches(&appsv1.Deployment{}, env.RequestSingleton(), builder.WithPredicates(env.ManagedWorkloadPredicate(env.InNamespaceNamed(legacyController))))
	b.Watches(&appsv1.DaemonSet{}, env.RequestSingleton(), builder.WithPredicates(env.ManagedWorkloadPredicate(runtimeWorkload(env))))
	b.Watches(&corev1.ServiceAccount{}, env.RequestSingleton(), builder.WithPredicates(predicate.NewPredicateFuncs(runtimeWorkload(env))))
	b.Watches(&corev1.ConfigMap{}, env.RequestSingleton(), builder.WithPredicates(env.ManagedConfigPredicate(env.InNamespaceNamed(dataplaneConfigName))))
	b.Watches(&corev1.Secret{}, env.RequestSingleton(), builder.WithPredicates(predicate.NewPredicateFuncs(secretWatched(env))))
}

// runtimeWorkload matches the dataplane and every origin workload or account
// left by earlier operator versions, so leftovers are pruned promptly.
func runtimeWorkload(env *component.Env) func(client.Object) bool {
	dataplane, origin := env.InNamespaceNamed(dataplaneName), env.InNamespaceWithPrefix(originPrefix)

	return func(obj client.Object) bool { return dataplane(obj) || origin(obj) }
}

// secretWatched matches the racer-state Secret.
func secretWatched(env *component.Env) func(client.Object) bool {
	return env.InNamespaceNamed(stateName)
}

// clusterCachePredicate passes spec changes and the transition into
// termination. A finalizer-held cache only gains a deletionTimestamp, which
// does not bump the generation, but origin validation must drop it right away.
func clusterCachePredicate() predicate.Predicate {
	return predicate.Or(
		predicate.GenerationChangedPredicate{},
		predicate.Funcs{
			CreateFunc: func(event.CreateEvent) bool { return false },
			DeleteFunc: func(event.DeleteEvent) bool { return false },
			UpdateFunc: func(e event.UpdateEvent) bool {
				if e.ObjectOld == nil || e.ObjectNew == nil {
					return false
				}

				return e.ObjectOld.GetDeletionTimestamp() == nil && e.ObjectNew.GetDeletionTimestamp() != nil
			},
			GenericFunc: func(event.GenericEvent) bool { return false },
		},
	)
}
