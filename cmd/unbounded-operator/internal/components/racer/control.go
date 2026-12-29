// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racer

import (
	"context"
	"fmt"

	admissionv1 "k8s.io/api/admissionregistration/v1"
	corev1 "k8s.io/api/core/v1"
	discoveryv1 "k8s.io/api/discovery/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"sigs.k8s.io/controller-runtime/pkg/client"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	manifests "github.com/Azure/unbounded/deploy/racer"
)

const (
	stateName = "racer-state"

	// stateUIDAnnotation records, on the dataplane DaemonSet and
	// ServiceAccount, the racer-state Secret the installation runs on. A
	// missing or replaced Secret then fails closed instead of silently
	// starting a new cluster identity.
	stateUIDAnnotation = "unbounded-cloud.io/racer-state-uid"
)

func objectMeta(name string) metav1.ObjectMeta { return metav1.ObjectMeta{Name: name} }

// controlState is what planning learned about the runtime state Secret.
type controlState struct {
	// uid is empty when racer-state does not exist yet.
	uid string
}

// planControl creates the state Secret and Leases when absent. Existing
// runtime-owned objects are never written. It fails closed when racer-state
// is gone or replaced after the installation recorded it.
func planControl(ctx context.Context, env *component.Env, plan *component.Plan, recorded string) (controlState, error) {
	objects, err := env.DecodeManifestFiles(manifests.Manifests, []string{"control.yaml"}, nil)
	if err != nil {
		return controlState{}, err
	}

	var state controlState

	for _, obj := range objects {
		current := obj.DeepCopy()

		err := env.LiveReader().Get(ctx, client.ObjectKeyFromObject(obj), current)
		if apierrors.IsNotFound(err) {
			if obj.GetKind() == "Secret" && recorded != "" {
				return controlState{}, fmt.Errorf("secret %s holding the Racer cluster identity %s is missing; restore it, or delete both DaemonSet and ServiceAccount %s to start a new cluster identity", stateName, recorded, dataplaneName)
			}

			plan.Add(component.Operation{Kind: component.OpCreateIfAbsent, Object: obj, Component: name})

			continue
		}

		if err != nil {
			return controlState{}, err
		}

		if err := validateAdoptable(current); err != nil {
			return controlState{}, err
		}

		if obj.GetKind() == "Secret" {
			state.uid = string(current.GetUID())
			if recorded != "" && recorded != state.uid {
				return controlState{}, fmt.Errorf("secret %s was replaced (UID %s, installation recorded %s); restore it, or delete both DaemonSet and ServiceAccount %s to start a new cluster identity", stateName, state.uid, recorded, dataplaneName)
			}
		}
	}

	return state, nil
}

// retiredWebhookObject is a namespaced or cluster-scoped object that an
// earlier release installed for the dataplane-served webhook.
type retiredWebhookObject struct {
	obj     client.Object
	gvk     schema.GroupVersionKind
	cluster bool
}

// retiredWebhookObjects are what earlier releases installed so that seats
// could serve the webhook: the selectorless Service and its EndpointSlice,
// and the policies that limited the dataplane's writes to them.
func retiredWebhookObjects() []retiredWebhookObject {
	core, admission := corev1.SchemeGroupVersion, admissionv1.SchemeGroupVersion
	objects := []retiredWebhookObject{
		{obj: &corev1.Service{ObjectMeta: objectMeta(retiredWebhookService)}, gvk: core.WithKind("Service")},
		{obj: &discoveryv1.EndpointSlice{ObjectMeta: objectMeta(retiredWebhookService)}, gvk: discoveryv1.SchemeGroupVersion.WithKind("EndpointSlice")},
	}

	for _, policy := range retiredWebhookPolicies {
		objects = append(objects,
			retiredWebhookObject{obj: &admissionv1.ValidatingAdmissionPolicyBinding{ObjectMeta: objectMeta(policy)}, gvk: admission.WithKind("ValidatingAdmissionPolicyBinding"), cluster: true},
			retiredWebhookObject{obj: &admissionv1.ValidatingAdmissionPolicy{ObjectMeta: objectMeta(policy)}, gvk: admission.WithKind("ValidatingAdmissionPolicy"), cluster: true})
	}

	return objects
}

const retiredWebhookService = "racer-webhook"

var retiredWebhookPolicies = []string{"racer-webhook-configuration", "racer-webhook-endpoints"}

// planRetiredWebhookCleanup deletes the retired webhook objects this operator
// owns. Objects someone else manages are left alone.
func planRetiredWebhookCleanup(ctx context.Context, env *component.Env, plan *component.Plan) error {
	for _, candidate := range retiredWebhookObjects() {
		obj := candidate.obj
		if !candidate.cluster {
			obj.SetNamespace(env.Namespace)
		}

		err := env.LiveReader().Get(ctx, client.ObjectKeyFromObject(obj), obj)
		if apierrors.IsNotFound(err) {
			continue
		}

		if err != nil {
			return err
		}

		if !owned(obj) {
			continue
		}

		obj.GetObjectKind().SetGroupVersionKind(candidate.gvk)
		plan.Add(component.Operation{Kind: component.OpDelete, Object: component.ToUnstructured(obj), Component: name})
	}

	return nil
}
