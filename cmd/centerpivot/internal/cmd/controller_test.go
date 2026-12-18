// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package cmd

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
)

func TestLoadConfig(t *testing.T) {
	t.Parallel()

	write := func(t *testing.T, content string) string {
		t.Helper()

		path := filepath.Join(t.TempDir(), "config.yaml")
		require.NoError(t, os.WriteFile(path, []byte(content), 0o600))

		return path
	}

	cfg, err := LoadConfig(write(t, "enableLeaderElection: true\n"))
	require.NoError(t, err)
	assert.Equal(t, Config{
		MetricsAddr: ":8080", ProbeAddr: ":8081", EnableLeaderElection: true, Workers: defaultWorkers,
		TridentAnnotationPrefix: "centerpivot.unbounded-cloud.io",
	}, cfg)

	cfg, err = LoadConfig(write(t, "workers: 8\ntridentAnnotationPrefix: updates.example.com\n"))
	require.NoError(t, err)
	assert.Equal(t, 8, cfg.Workers)
	assert.Equal(t, "updates.example.com", cfg.TridentAnnotationPrefix)

	for _, prefix := range []string{"", "example.com/", "Example", "a..b"} {
		_, err := LoadConfig(write(t, "tridentAnnotationPrefix: '"+prefix+"'\n"))
		require.ErrorContains(t, err, "tridentAnnotationPrefix")
	}

	for _, bad := range []string{"polciySource: configMap", "policySource: auto", "policySource: configMap", "allowedSources: []", "workers: 2\n---\nworkers: 4"} {
		_, err = LoadConfig(write(t, bad))
		require.Error(t, err, bad)
	}

	cfg, err = LoadConfig(write(t, "machineOperations: true\nnodeInfoSelector: {key: value}\n"))
	require.NoError(t, err)
	assert.True(t, cfg.MachineOperations)

	for _, bad := range []string{"{}", "{key: val, other: val}", "{bad/key/name: val}", "{key: 'not a label'}"} {
		_, err = LoadConfig(write(t, "nodeInfoSelector: "+bad))
		require.ErrorContains(t, err, "nodeInfoSelector")
	}
}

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
