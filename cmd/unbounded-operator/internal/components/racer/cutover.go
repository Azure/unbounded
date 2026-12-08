// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racer

import (
	"context"
	"sort"

	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/workload"
)

const (
	// protocolEpochAnnotation on the dataplane Pod template names the
	// protocol epoch its Pods run. Pods without it run an epoch before 1.
	protocolEpochAnnotation = "unbounded-cloud.io/racer-protocol-epoch"

	// protocolEpoch is the epoch of this release's dataplane. Bump it with
	// any change that stops old and new dataplanes from sharing the control
	// plane, for example the control state record, keyring bundle, control
	// wire schema or delta version, the cluster CA scheme, or the seat and
	// primary Lease protocol. A Pod of another epoch could keep a seat or
	// the primary Lease that the new Pods cannot use, so a one-at-a-time
	// rollout would wait forever for the first new Pod to become ready.
	// Changing the epoch makes the operator replace every older Pod at once
	// instead (a cold cutover). Same-epoch upgrades keep the rolling update.
	protocolEpoch = "1"

	// cutoverFailureDomain keeps a failed Pod delete, such as one that lost
	// a resourceVersion race, from skipping the rest of the pass.
	cutoverFailureDomain = "racer-cutover"
)

// cutoverPlan is what one pass does about dataplane Pods of other epochs.
type cutoverPlan struct {
	// remove lists the Pods to delete now.
	remove []corev1.Pod
	// pending is true while Pods of another epoch remain, whether or not
	// they can be removed in this pass.
	pending bool
}

// planCutoverPods decides the cutover from the live DaemonSet and its Pods.
// Pods of another epoch are deleted together, but only once the DaemonSet
// controller has observed a template of the current epoch, so they are
// replaced by current Pods rather than recreated as they were. It keeps no
// state: an operator restart reads the same objects and reaches the same
// decision, and a pass with nothing left to replace does nothing.
func planCutoverPods(ds *appsv1.DaemonSet, pods []corev1.Pod) cutoverPlan {
	var plan cutoverPlan

	if ds == nil || ds.DeletionTimestamp != nil {
		return plan
	}

	for i := range pods {
		pod := &pods[i]
		if pod.DeletionTimestamp != nil || pod.Annotations[protocolEpochAnnotation] == protocolEpoch {
			continue
		}

		if ref := metav1.GetControllerOf(pod); ref == nil || ref.UID != ds.UID {
			continue
		}

		plan.pending = true

		if ds.Spec.Template.Annotations[protocolEpochAnnotation] == protocolEpoch && ds.Status.ObservedGeneration >= ds.Generation {
			plan.remove = append(plan.remove, *pod)
		}
	}

	sort.Slice(plan.remove, func(i, j int) bool { return plan.remove[i].Name < plan.remove[j].Name })

	return plan
}

// planCutover reads the live dataplane DaemonSet and Pods and adds a delete
// for every Pod that must be replaced now. It reports whether a cutover is
// still in progress.
func planCutover(ctx context.Context, env *component.Env, plan *component.Plan) (bool, error) {
	ds := &appsv1.DaemonSet{}

	err := env.LiveReader().Get(ctx, objectKey(env, dataplaneName), ds)
	if apierrors.IsNotFound(err) {
		return false, nil
	}

	if err != nil {
		return false, err
	}

	if !owned(ds) {
		return false, nil
	}

	pods := &corev1.PodList{}
	if err := env.LiveReader().List(ctx, pods, client.InNamespace(env.Namespace), client.MatchingLabels(workload.Labels())); err != nil {
		return false, err
	}

	cutover := planCutoverPods(ds, pods.Items)
	for i := range cutover.remove {
		pod := cutover.remove[i]
		target := &corev1.Pod{
			TypeMeta:   metav1.TypeMeta{APIVersion: "v1", Kind: "Pod"},
			ObjectMeta: metav1.ObjectMeta{Name: pod.Name, Namespace: pod.Namespace, UID: pod.UID, ResourceVersion: pod.ResourceVersion},
		}
		plan.Add(component.Operation{Kind: component.OpDelete, Object: component.ToUnstructured(target), Component: name, FailureDomain: cutoverFailureDomain})
	}

	return cutover.pending, nil
}
