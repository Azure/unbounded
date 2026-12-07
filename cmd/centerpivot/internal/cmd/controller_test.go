// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cmd

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
)

func TestTrimNodeKeepsWhatTheControllerReads(t *testing.T) {
	t.Parallel()

	node := &corev1.Node{
		ObjectMeta: metav1.ObjectMeta{
			Name: "acl-1", UID: "acl-1-uid", ResourceVersion: "7",
			Labels:        map[string]string{"centerpivot.unbounded-cloud.io/managed": "true"},
			Annotations:   map[string]string{"centerpivot.unbounded-cloud.io/agent-info": "{}"},
			ManagedFields: []metav1.ManagedFieldsEntry{{Manager: "kubelet"}},
		},
		Spec: corev1.NodeSpec{
			Unschedulable: true,
			Taints:        []corev1.Taint{{Key: "centerpivot.unbounded-cloud.io/updating", Effect: corev1.TaintEffectNoSchedule}},
		},
		Status: corev1.NodeStatus{
			Conditions:      []corev1.NodeCondition{{Type: corev1.NodeReady, Status: corev1.ConditionTrue}},
			Images:          []corev1.ContainerImage{{Names: []string{"registry.example.com/big:1"}, SizeBytes: 1 << 30}},
			VolumesInUse:    []corev1.UniqueVolumeName{"kubernetes.io/csi/disk"},
			VolumesAttached: []corev1.AttachedVolume{{Name: "kubernetes.io/csi/disk"}},
		},
	}

	want := node.DeepCopy()
	want.ManagedFields = nil
	want.Status.Images = nil
	want.Status.VolumesInUse = nil
	want.Status.VolumesAttached = nil

	trimmed, err := trimNode(node)
	require.NoError(t, err)
	assert.Equal(t, want, trimmed)

	other := &corev1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "web"}}
	same, err := trimNode(other)
	require.NoError(t, err)
	assert.Same(t, other, same, "only Nodes are trimmed")
}
