// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racer

import (
	"fmt"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	racerv1 "github.com/Azure/unbounded/api/racer/v1alpha1"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/workload"
)

func poolNodes(count, gpu int) []metav1.PartialObjectMetadata {
	nodes := make([]metav1.PartialObjectMetadata, count)
	for i := range nodes {
		nodes[i].Name = fmt.Sprintf("node-%d", i)
		if i < gpu {
			nodes[i].Labels = map[string]string{"gpu": "yes"}
		}
	}

	return nodes
}

func poolCache(name string, selector *metav1.LabelSelector) racerv1.ClusterCache {
	return racerv1.ClusterCache{
		ObjectMeta: metav1.ObjectMeta{Name: name},
		Spec:       racerv1.ClusterCacheSpec{NodeSelector: selector},
	}
}

func poolPods(count int) []corev1.Pod {
	pods := make([]corev1.Pod, count)
	for i := range pods {
		pods[i].Name = fmt.Sprintf("racer-%d", i)
		pods[i].Spec.NodeName = fmt.Sprintf("node-%d", i)
		pods[i].Status.Phase = corev1.PodRunning
	}

	return pods
}

func TestPoolsOverLimitCountsSelectedRacerNodes(t *testing.T) {
	gpu := &metav1.LabelSelector{MatchLabels: map[string]string{"gpu": "yes"}}
	caches := []racerv1.ClusterCache{
		poolCache("wide", nil),
		poolCache("narrow", gpu),
	}

	// Within the limit: every pool fits.
	require.Empty(t, poolsOverLimit(caches, poolNodes(maxPoolNodes, 10), poolPods(maxPoolNodes)))

	// One more Racer node: the default pool is over, the selector pool is not.
	require.Equal(t, []string{"wide (257 nodes)"},
		poolsOverLimit(caches, poolNodes(maxPoolNodes+1, 10), poolPods(maxPoolNodes+1)))

	// Both over, reported in name order.
	require.Equal(t,
		[]string{"narrow (300 nodes)", "wide (300 nodes)"},
		poolsOverLimit(caches, poolNodes(300, 300), poolPods(300)))

	// An empty selector selects every Racer node, like an absent one.
	require.Equal(t,
		[]string{"empty (257 nodes)"},
		poolsOverLimit([]racerv1.ClusterCache{poolCache("empty", &metav1.LabelSelector{})}, poolNodes(257, 0), poolPods(257)))
}

func TestPoolsOverLimitIgnoresSelectedNodesWithoutRacerPods(t *testing.T) {
	caches := []racerv1.ClusterCache{poolCache("wide", nil)}

	// More than 256 selected Nodes but only 256 Racer nodes: no report.
	require.Empty(t, poolsOverLimit(caches, poolNodes(400, 0), poolPods(maxPoolNodes)))

	// More than 256 Racer nodes: report, counting only Racer nodes.
	require.Equal(t, []string{"wide (257 nodes)"},
		poolsOverLimit(caches, poolNodes(400, 0), poolPods(maxPoolNodes+1)))
}

func TestPoolsOverLimitCountsEachRacerNodeOnce(t *testing.T) {
	caches := []racerv1.ClusterCache{poolCache("wide", nil)}

	pods := append(poolPods(maxPoolNodes), poolPods(1)...)
	require.Empty(t, poolsOverLimit(caches, poolNodes(300, 0), pods))

	// Terminating, finished, and unscheduled Pods are not Racer nodes.
	ignored := poolPods(3)
	now := metav1.Now()
	ignored[0].DeletionTimestamp = &now
	ignored[1].Status.Phase = corev1.PodFailed
	ignored[2].Spec.NodeName = ""
	require.Empty(t, poolsOverLimit(caches, poolNodes(300, 0), append(poolPods(maxPoolNodes), ignored...)))
}

func TestPoolsOverLimitSkipsDeletedAndInvalidCaches(t *testing.T) {
	deleted := poolCache("deleted", nil)
	now := metav1.Now()
	deleted.DeletionTimestamp = &now
	invalid := poolCache("invalid", &metav1.LabelSelector{
		MatchExpressions: []metav1.LabelSelectorRequirement{{Key: "gpu", Operator: "Bogus"}},
	})

	require.Empty(t, poolsOverLimit([]racerv1.ClusterCache{deleted, invalid}, poolNodes(400, 0), poolPods(400)))
}

func TestPoolTooLargeMessageNamesCachesAndLimit(t *testing.T) {
	message := poolTooLargeMessage([]string{"a (300 nodes)", "b (400 nodes)"})
	require.True(t, strings.Contains(message, "256"), message)
	require.True(t, strings.Contains(message, "a (300 nodes); b (400 nodes)"), message)
}

func TestOversizedPoolsCountsOnlyRacerDataplanePods(t *testing.T) {
	const namespace = "custom-system"

	objects := []client.Object{func() *racerv1.ClusterCache {
		cache := poolCache("wide", nil)
		return &cache
	}()}

	for i := range maxPoolNodes + 2 {
		objects = append(objects, &corev1.Node{ObjectMeta: metav1.ObjectMeta{
			Name: fmt.Sprintf("node-%d", i),
		}})
	}

	pod := func(name, node string, labels map[string]string) *corev1.Pod {
		return &corev1.Pod{
			ObjectMeta: metav1.ObjectMeta{Name: name, Namespace: namespace, Labels: labels},
			Spec:       corev1.PodSpec{NodeName: node},
			Status:     corev1.PodStatus{Phase: corev1.PodRunning},
		}
	}

	// Every selected Node runs a Pod, but only maxPoolNodes run a Racer
	// dataplane Pod.
	for i := range maxPoolNodes + 2 {
		labels := map[string]string{"app": "other"}
		if i < maxPoolNodes {
			labels = workload.Labels()
		}

		objects = append(objects, pod(fmt.Sprintf("pod-%d", i), fmt.Sprintf("node-%d", i), labels))
	}

	env := testEnv(t, objects...)

	oversized, err := oversizedPools(t.Context(), env)
	require.NoError(t, err)
	require.Empty(t, oversized)

	// One more Racer dataplane Pod puts the default pool over the cap.
	require.NoError(t, env.Client.Create(t.Context(),
		pod("racer-extra", fmt.Sprintf("node-%d", maxPoolNodes), workload.Labels())))

	oversized, err = oversizedPools(t.Context(), env)
	require.NoError(t, err)
	require.Equal(t, []string{fmt.Sprintf("wide (%d nodes)", maxPoolNodes+1)}, oversized)
}
