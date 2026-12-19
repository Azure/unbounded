// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package centerpivot

import (
	"context"
	"fmt"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/log"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/operatorapi"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
)

const inventoryPage = 250

type blockers struct {
	counts map[string]int
	first  string
}

func (b *blockers) add(reason, object string) {
	if reason == "" {
		return
	}

	if b.first == "" {
		b.first = object
		b.counts = map[string]int{}
	}

	b.counts[reason]++
}

// A Machine may already be Idle when a Node patch is still outstanding.
// Page the live reads so large Node status objects don't occupy the cache.
func inspect(ctx context.Context, r client.Reader) (blockers, error) {
	var b blockers

	for next := ""; ; {
		var list metav1.PartialObjectMetadataList
		list.SetGroupVersionKind(unboundedv1alpha3.GroupVersion.WithKind("MachineList"))

		if err := r.List(ctx, &list, client.Limit(inventoryPage), client.Continue(next)); err != nil {
			return b, fmt.Errorf("check Machine cleanup: %w", err)
		}

		for i := range list.Items {
			m := &list.Items[i]
			b.add(operatorapi.MachineBlocker(m), "Machine "+m.Name)
		}

		next = list.Continue
		if next == "" {
			break
		}
	}

	for next := ""; ; {
		var list corev1.NodeList
		if err := r.List(ctx, &list, client.Limit(inventoryPage), client.Continue(next)); err != nil {
			return b, fmt.Errorf("check Node cleanup: %w", err)
		}

		for i := range list.Items {
			node := &list.Items[i]
			b.add(operatorapi.NodeBlocker(node), "Node "+node.Name)
		}

		next = list.Continue
		if next == "" {
			break
		}
	}

	return b, nil
}

// Each pass acts on observed resources, so a restart resumes the same step.
// Quiescence is rechecked before every removal. An enabling Site causes the
// ordinary install plan to restore anything already removed.
func (c Component) shutdown(ctx context.Context, env *component.Env, installed *component.Plan, control operatorapi.Control, now time.Time) (*component.Plan, component.Result, error) {
	waiting := func(plan *component.Plan, message string) (*component.Plan, component.Result, error) {
		log.FromContext(ctx).Info("Centerpivot shutdown", "status", message)
		return plan, component.NotReadyAfter("ShuttingDown", message, shutdownPoll), nil
	}
	if now.Sub(control.ShutdownSince) < shutdownFence {
		return waiting(installed, "new checks stopped; waiting for in-flight requests to settle")
	}

	r := env.LiveReader()

	b, err := inspect(ctx, r)
	if err != nil {
		return nil, component.Result{}, err
	}

	var current unboundedv1alpha3.SiteList
	if err := r.List(ctx, &current); err != nil {
		return nil, component.Result{}, err
	}

	for i := range current.Items {
		if EnabledFor(&current.Items[i]) && current.Items[i].DeletionTimestamp.IsZero() {
			return waiting(component.NewPlan(), "an enabling Site appeared; refreshing installation")
		}
	}

	if b.first != "" {
		// Release only settled diagnostic protections, and only once the
		// live inventory has no other reason to retain the installation.
		if len(b.counts) == 1 && b.counts["autoscaler protection"] > 0 {
			control.ReleaseDiagnostics = true

			installed, err = c.installPlan(env, control)
			if err != nil {
				return nil, component.Result{}, err
			}
		}

		return waiting(installed, fmt.Sprintf("waiting for cleanup: %v; inspect %s", b.counts, b.first))
	}

	// The executor normally removes admission before workloads. Separate
	// passes keep restrictions until writers and their access have gone.
	writers, resources, last := component.NewPlan(), component.NewPlan(), component.NewPlan()

	var protection []component.Operation

	for _, op := range installed.Operations {
		obj := op.Object
		if obj.GetName() == operatorapi.StateProtection {
			if obj.GetKind() == "ValidatingAdmissionPolicy" {
				// Once the writers have exited, no service account may supply
				// new state, even if the previous account name is reused.
				if err := unstructured.SetNestedSlice(obj.Object, []any{map[string]any{"name": "protect-disabled-state", "expression": "true"}}, "spec", "matchConditions"); err != nil {
					return nil, component.Result{}, err
				}
			}

			protection = append(protection, op)

			continue
		}

		del := component.Operation{Component: name, Kind: component.OpDelete, Object: obj}
		if obj.GetKind() == "ConfigMap" && obj.GetName() == name {
			last.Add(del)
			continue
		}

		live := &unstructured.Unstructured{}
		live.SetGroupVersionKind(obj.GroupVersionKind())

		if err := r.Get(ctx, client.ObjectKeyFromObject(obj), live); apierrors.IsNotFound(err) {
			continue
		} else if err != nil {
			return nil, component.Result{}, err
		}

		switch obj.GetKind() {
		case "Deployment", "DaemonSet", "ClusterRoleBinding", "RoleBinding":
			writers.Add(del)
		default:
			resources.Add(del)
		}
	}

	if len(protection) != 2 {
		return nil, component.Result{}, fmt.Errorf("missing Machine state protection policy or binding")
	}

	if last.Len() != 1 {
		return nil, component.Result{}, fmt.Errorf("expected one installation ConfigMap")
	}

	if writers.Len() > 0 {
		return waiting(writers, "stopping workloads and revoking access")
	}

	var pods corev1.PodList
	if err := r.List(ctx, &pods, client.InNamespace(env.Namespace)); err != nil {
		return nil, component.Result{}, err
	}

	for i := range pods.Items {
		pod := &pods.Items[i]
		if pod.Spec.ServiceAccountName == name || pod.Spec.ServiceAccountName == nodeInfoName {
			return waiting(writers, "waiting for Pod "+pod.Name+" to exit")
		}
	}

	if resources.Len() > 0 {
		return waiting(resources, "removing remaining permissions and workload admission policies")
	}

	for _, op := range protection {
		last.Operations[0].DependsOn = append(last.Operations[0].DependsOn, op.Ref())
		last.Add(op)
	}

	return waiting(last, "removing the installation ConfigMap; preserving protected Machine state and administrator policies")
}
