// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package drain moves pods off a node with kubectl drain's rules
// (k8s.io/kubectl/pkg/drain), one step at a time so a caller never blocks on
// it, and tracks the workloads whose pods it moved until they recover.
//
// Each step looks at the node's pods once, with Pods, and evicts exactly
// those, with Evict, so the workloads a caller records from a look cover
// every pod evicted after it.
package drain

import (
	"context"
	"errors"
	"fmt"
	"io"
	"slices"

	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	policyv1 "k8s.io/api/policy/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes"
	kubectldrain "k8s.io/kubectl/pkg/drain"
)

// Options are the kubectl drain settings an administrator can change.
type Options struct {
	// DeleteEmptyDirData is kubectl drain --delete-emptydir-data.
	DeleteEmptyDirData bool
	// Force is kubectl drain --force: it moves pods with no controller.
	Force bool
}

// Workload is a Deployment, StatefulSet, or ReplicaSet whose pods a drain
// moves, with how many of its pods were available before the drain.
type Workload struct {
	Kind      string `json:"kind"`
	Namespace string `json:"namespace"`
	Name      string `json:"name"`
	Available int32  `json:"available"`
}

// Is reports whether w and other are the same workload, however many of
// their pods were available when each was seen.
func (w Workload) Is(other Workload) bool {
	return w.Kind == other.Kind && w.Namespace == other.Namespace && w.Name == other.Name
}

// Drainer drains nodes.
type Drainer struct {
	Client kubernetes.Interface
}

// Pods are the pods a drain of a node moves, as one look at the node found
// them.
type Pods struct {
	// Workloads are the Deployments, StatefulSets, and ReplicaSets the pods
	// belong to, with how many of each's pods are available now. Pods of
	// other controllers aren't tracked.
	Workloads []Workload
	// Refused says why the drain rules won't move some of the node's pods.
	// Evict moves none while it's set.
	Refused error

	pods []corev1.Pod
}

// helper selects pods with the rules of `kubectl drain --ignore-daemonsets` and opts.
func (d *Drainer) helper(ctx context.Context, opts Options) *kubectldrain.Helper {
	return &kubectldrain.Helper{
		Ctx:                 ctx,
		Client:              d.Client,
		Force:               opts.Force,
		IgnoreAllDaemonSets: true,
		DeleteEmptyDirData:  opts.DeleteEmptyDirData,
		Out:                 io.Discard,
		ErrOut:              io.Discard,
	}
}

// Check returns why the node can't be drained now, or nil if it can: the drain
// rules, then a dry-run eviction of each pod a drain would move, which a
// PodDisruptionBudget can refuse.
func (d *Drainer) Check(ctx context.Context, node string, opts Options) error {
	list, errs := d.helper(ctx, opts).GetPodsForDeletion(node)
	if len(errs) > 0 {
		return errors.Join(errs...)
	}

	return d.evictPods(ctx, list.Pods(), true)
}

// Pods looks at the node's pods that a drain moves, and the workloads they
// belong to. Each workload's availability is read once, however many of its
// pods the node runs.
func (d *Drainer) Pods(ctx context.Context, node string, opts Options) (*Pods, error) {
	list, errs := d.helper(ctx, opts).GetPodsForDeletion(node)
	if list == nil {
		return nil, errors.Join(errs...)
	}

	pods := &Pods{Refused: errors.Join(errs...), pods: list.Pods()}

	type owner struct{ namespace, kind, name string }

	seen := map[owner]bool{}

	for i := range pods.pods {
		ref := metav1.GetControllerOf(&pods.pods[i])
		if ref == nil {
			continue
		}

		key := owner{pods.pods[i].Namespace, ref.Kind, ref.Name}
		if seen[key] {
			continue
		}

		seen[key] = true

		workload, ok, err := d.workloadOf(ctx, key.namespace, ref)
		if err != nil {
			return nil, err
		}

		if ok && !slices.ContainsFunc(pods.Workloads, workload.Is) {
			pods.Workloads = append(pods.Workloads, workload)
		}
	}

	return pods, nil
}

// Evict asks once to evict each of the pods, and returns how many were on the
// node when they were looked at, including those shutting down. Evictions a
// PodDisruptionBudget refuses are asked again at the next look.
func (d *Drainer) Evict(ctx context.Context, pods *Pods) (int, error) {
	if pods.Refused != nil {
		return 0, pods.Refused
	}

	if err := d.evictPods(ctx, pods.pods, false); err != nil {
		return 0, err
	}

	return len(pods.pods), nil
}

func (d *Drainer) evictPods(ctx context.Context, pods []corev1.Pod, dryRun bool) error {
	for i := range pods {
		pod := &pods[i]
		if pod.DeletionTimestamp != nil {
			continue
		}

		// A replacement can reuse the name on another node. Evict only the UID
		// we listed, leaving the grace period to the pod.
		opts := &metav1.DeleteOptions{Preconditions: &metav1.Preconditions{UID: &pod.UID}}
		if dryRun {
			opts.DryRun = []string{metav1.DryRunAll}
		}

		err := d.Client.PolicyV1().Evictions(pod.Namespace).Evict(ctx, &policyv1.Eviction{
			ObjectMeta:    metav1.ObjectMeta{Namespace: pod.Namespace, Name: pod.Name},
			DeleteOptions: opts,
		})
		if err == nil || apierrors.IsNotFound(err) {
			continue
		}

		// During a drain, the next pass lists again after a UID conflict or
		// a budget refusal. A dry run must report either to the caller.
		if !dryRun && (apierrors.IsConflict(err) || apierrors.IsTooManyRequests(err)) {
			continue
		}

		return fmt.Errorf("evict pod %s/%s: %w", pod.Namespace, pod.Name, err)
	}

	return nil
}

// workloadOf returns the workload a pod's controller belongs to: a
// ReplicaSet's Deployment if it has one.
func (d *Drainer) workloadOf(ctx context.Context, namespace string, owner *metav1.OwnerReference) (Workload, bool, error) {
	switch owner.Kind {
	case "ReplicaSet":
		rs, err := d.Client.AppsV1().ReplicaSets(namespace).Get(ctx, owner.Name, metav1.GetOptions{})
		if apierrors.IsNotFound(err) {
			return Workload{}, false, nil
		}

		if err != nil {
			return Workload{}, false, fmt.Errorf("get ReplicaSet %s/%s: %w", namespace, owner.Name, err)
		}

		if deployment := metav1.GetControllerOf(rs); deployment != nil && deployment.Kind == "Deployment" {
			return d.workloadOf(ctx, namespace, deployment)
		}

		return Workload{Kind: owner.Kind, Namespace: namespace, Name: owner.Name, Available: rs.Status.AvailableReplicas}, true, nil
	case "Deployment", "StatefulSet":
		available, _, found, err := d.availability(ctx, Workload{Kind: owner.Kind, Namespace: namespace, Name: owner.Name})
		if err != nil || !found {
			return Workload{}, false, err
		}

		return Workload{Kind: owner.Kind, Namespace: namespace, Name: owner.Name, Available: available}, true, nil
	default:
		return Workload{}, false, nil
	}
}

// Recovered reports whether every workload has as many pods available as it
// had before the drain, or as many as it now wants, if that's fewer. A
// workload that no longer exists has recovered.
func (d *Drainer) Recovered(ctx context.Context, workloads []Workload) (bool, error) {
	for _, workload := range workloads {
		available, wanted, found, err := d.availability(ctx, workload)
		if err != nil {
			return false, err
		}

		if found && available < min(workload.Available, wanted) {
			return false, nil
		}
	}

	return true, nil
}

// availability returns how many of a workload's pods are available, and how
// many it wants.
func (d *Drainer) availability(ctx context.Context, workload Workload) (available, wanted int32, found bool, err error) {
	apps := d.Client.AppsV1()

	var replicas *int32

	switch workload.Kind {
	case "Deployment":
		var obj *appsv1.Deployment

		obj, err = apps.Deployments(workload.Namespace).Get(ctx, workload.Name, metav1.GetOptions{})
		if err == nil {
			available, replicas = obj.Status.AvailableReplicas, obj.Spec.Replicas
		}
	case "StatefulSet":
		var obj *appsv1.StatefulSet

		obj, err = apps.StatefulSets(workload.Namespace).Get(ctx, workload.Name, metav1.GetOptions{})
		if err == nil {
			available, replicas = obj.Status.AvailableReplicas, obj.Spec.Replicas
		}
	case "ReplicaSet":
		var obj *appsv1.ReplicaSet

		obj, err = apps.ReplicaSets(workload.Namespace).Get(ctx, workload.Name, metav1.GetOptions{})
		if err == nil {
			available, replicas = obj.Status.AvailableReplicas, obj.Spec.Replicas
		}
	default:
		return 0, 0, false, nil
	}

	if apierrors.IsNotFound(err) {
		return 0, 0, false, nil
	}

	if err != nil {
		return 0, 0, false, fmt.Errorf("get %s %s/%s: %w", workload.Kind, workload.Namespace, workload.Name, err)
	}

	// A workload that doesn't set its replicas wants one, as the API defaults
	// it.
	wanted = 1
	if replicas != nil {
		wanted = *replicas
	}

	return available, wanted, true, nil
}
