// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package injector

import (
	"context"
	"sort"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/labels"
)

// cacheRequirements looks up cache and returns the node requirements its
// spec.nodeSelector adds: each matchLabels entry becomes an In requirement
// with one value, in key order, and each matchExpressions entry is copied.
// The four LabelSelector operators have the same names and meaning in a
// NodeSelectorRequirement. Empty when the cache has no selector or an empty
// one. The selector is validated the way the API server does.
func cacheRequirements(ctx context.Context, cache, annotation string, lookups Lookups) ([]corev1.NodeSelectorRequirement, error) {
	sel, found, err := lookups.Cache(ctx, cache)
	if err != nil {
		return nil, unavailable("ClusterCache %q named by annotation %s could not be looked up; retry", cache, annotation)
	}

	if !found {
		return nil, deny("annotation %s names ClusterCache %q, which does not exist", annotation, cache)
	}

	if sel == nil {
		return nil, nil
	}

	if _, err := metav1.LabelSelectorAsSelector(sel); err != nil {
		return nil, deny("ClusterCache %q named by annotation %s has an invalid spec.nodeSelector: %v", cache, annotation, err)
	}

	keys := make([]string, 0, len(sel.MatchLabels))
	for k := range sel.MatchLabels {
		keys = append(keys, k)
	}

	sort.Strings(keys)

	reqs := make([]corev1.NodeSelectorRequirement, 0, len(keys)+len(sel.MatchExpressions))
	for _, k := range keys {
		reqs = append(reqs, corev1.NodeSelectorRequirement{Key: k, Operator: corev1.NodeSelectorOpIn, Values: []string{sel.MatchLabels[k]}})
	}

	for _, e := range sel.MatchExpressions {
		r := corev1.NodeSelectorRequirement{Key: e.Key, Operator: corev1.NodeSelectorOperator(e.Operator)}
		if len(e.Values) != 0 {
			r.Values = append([]string(nil), e.Values...)
		}

		reqs = append(reqs, r)
	}

	return reqs, nil
}

// checkBoundNode checks a pod bound with spec.nodeName against its cache's
// selector, given as pool requirements. Such a pod bypasses the scheduler,
// so the node affinity the webhook adds does not constrain it. It does
// nothing, and looks nothing up, when the pod is unbound or pool is empty.
func checkBoundNode(ctx context.Context, node string, pool []corev1.NodeSelectorRequirement, cache string, lookups Lookups) error {
	if node == "" || len(pool) == 0 {
		return nil
	}

	nodeLabels, found, err := lookups.Node(ctx, node)
	if err != nil {
		return unavailable("Node %q named by pod spec.nodeName could not be looked up to check it against ClusterCache %q; retry", node, cache)
	}

	if !found {
		return deny("pod spec.nodeName %q names a Node that does not exist, so it cannot be checked against the spec.nodeSelector of ClusterCache %q", node, cache)
	}

	selector, err := poolSelector(pool)
	if err != nil || !selector.Matches(labels.Set(nodeLabels)) {
		return deny("pod spec.nodeName %q does not match the spec.nodeSelector of ClusterCache %q, so the cache is not served there", node, cache)
	}

	return nil
}

// poolSelector turns pool requirements back into a label selector.
func poolSelector(pool []corev1.NodeSelectorRequirement) (labels.Selector, error) {
	sel := &metav1.LabelSelector{}
	for _, r := range pool {
		sel.MatchExpressions = append(sel.MatchExpressions, metav1.LabelSelectorRequirement{
			Key: r.Key, Operator: metav1.LabelSelectorOperator(r.Operator), Values: r.Values,
		})
	}

	return metav1.LabelSelectorAsSelector(sel)
}
