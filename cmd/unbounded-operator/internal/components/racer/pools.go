// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racer

import (
	"context"
	"fmt"
	"slices"
	"strings"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/labels"
	"sigs.k8s.io/controller-runtime/pkg/client"

	racerv1 "github.com/Azure/unbounded/api/racer/v1alpha1"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/workload"
)

// maxPoolNodes is the most Racer nodes one ClusterCache's node pool may hold.
// It must match the Rust dataplane's topology::FULL_MESH_MAX, which the
// authority uses as MAX_POOL_MEMBERS. Every pool is a full mesh, so the
// dataplane leaves a larger pool's caches out of its publication.
// A ClusterCache without spec.nodeSelector pools every Racer node.
const maxPoolNodes = 256

const reasonPoolTooLarge = "PoolTooLarge"

// oversizedPools names the ClusterCaches whose node pool holds more than
// maxPoolNodes Racer nodes, with the count. Selectors the dataplane rejects
// are skipped; that rejection is reported separately.
func oversizedPools(ctx context.Context, env *component.Env) ([]string, error) {
	caches := &racerv1.ClusterCacheList{}
	if err := env.LiveReader().List(ctx, caches); err != nil {
		return nil, err
	}

	if len(caches.Items) == 0 {
		return nil, nil
	}

	nodes := &metav1.PartialObjectMetadataList{}
	nodes.SetGroupVersionKind(corev1.SchemeGroupVersion.WithKind("NodeList"))

	if err := env.LiveReader().List(ctx, nodes); err != nil {
		return nil, err
	}

	pods := &corev1.PodList{}
	if err := env.LiveReader().List(ctx, pods,
		client.InNamespace(env.Namespace),
		client.MatchingLabels(workload.Labels())); err != nil {
		return nil, err
	}

	return poolsOverLimit(caches.Items, nodes.Items, pods.Items), nil
}

// poolsOverLimit counts the Racer nodes each live ClusterCache selects and
// reports those over maxPoolNodes, sorted by name. pods must already be
// limited to Racer dataplane Pods, as oversizedPools does.
//
// An exact match with the authority's membership is not observable here: it
// also depends on DaemonSet ownership, Pod reports and Node readiness, and a
// member can briefly outlive its Pod. Counting selected Nodes with a live
// Racer dataplane Pod is the closest signal, and it avoids reporting a pool
// only because more than maxPoolNodes Nodes match the selector.
func poolsOverLimit(caches []racerv1.ClusterCache, nodes []metav1.PartialObjectMetadata, pods []corev1.Pod) []string {
	racerNodes := make(map[string]struct{}, len(pods))

	for i := range pods {
		pod := &pods[i]
		if pod.DeletionTimestamp != nil || pod.Spec.NodeName == "" {
			continue
		}

		if pod.Status.Phase == corev1.PodFailed || pod.Status.Phase == corev1.PodSucceeded {
			continue
		}

		racerNodes[pod.Spec.NodeName] = struct{}{}
	}

	var oversized []string

	for i := range caches {
		cache := &caches[i]
		if cache.DeletionTimestamp != nil {
			continue
		}

		selector := labels.Everything()

		if cache.Spec.NodeSelector != nil {
			parsed, err := metav1.LabelSelectorAsSelector(cache.Spec.NodeSelector)
			if err != nil {
				continue
			}

			selector = parsed
		}

		count := 0

		for j := range nodes {
			_, racer := racerNodes[nodes[j].Name]
			if racer && selector.Matches(labels.Set(nodes[j].Labels)) {
				count++
			}
		}

		if count > maxPoolNodes {
			oversized = append(oversized, fmt.Sprintf("%s (%d nodes)", cache.Name, count))
		}
	}

	slices.Sort(oversized)

	return oversized
}

// poolTooLargeMessage explains a PoolTooLarge condition.
func poolTooLargeMessage(oversized []string) string {
	return fmt.Sprintf("Racer node pools are limited to %d nodes; set spec.nodeSelector to select fewer nodes for ClusterCache %s",
		maxPoolNodes, strings.Join(oversized, "; "))
}
