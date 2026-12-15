// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package nodeinfo

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/go-logr/logr"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes/fake"
	k8stesting "k8s.io/client-go/testing"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
)

const annotation = "centerpivot.unbounded-cloud.io/agent-info"

// hostFiles writes a host's machine-id and os-release, as ACL writes it with
// imageVersion, or without IMAGE_VERSION when it's empty, and returns a
// publisher reading them.
func hostFiles(t *testing.T, client *fake.Clientset, imageVersion string) *Publisher {
	t.Helper()

	osRelease := "NAME=\"Microsoft Azure Container Linux\"\nVERSION_ID=3.0.20261128\nBUILD_ID=1270985\n"
	if imageVersion != "" {
		osRelease += "IMAGE_ID=\"1es\"\nIMAGE_VERSION=\"" + imageVersion + "\"\n"
	}

	dir := t.TempDir()
	machineIDPath, osReleasePath := filepath.Join(dir, "machine-id"), filepath.Join(dir, "os-release")
	require.NoError(t, os.WriteFile(machineIDPath, []byte("34a267d412544d6a9e97b5ba6762f6e7\n"), 0o600))
	require.NoError(t, os.WriteFile(osReleasePath, []byte(osRelease), 0o600))

	return &Publisher{
		Client: client, NodeName: "acl-1", MachineIDPath: machineIDPath, OSReleasePath: osReleasePath,
		VersionKey: names.VersionKey, Annotation: annotation, Log: logr.Discard(),
	}
}

func TestPublish(t *testing.T) {
	t.Parallel()

	client := fake.NewClientset(&corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "acl-1"}})
	publisher := hostFiles(t, client, "3.20261128.1")

	require.NoError(t, publisher.Publish(t.Context()))

	node, err := client.CoreV1().Nodes().Get(t.Context(), "acl-1", metav1.GetOptions{})
	require.NoError(t, err)
	assert.JSONEq(t, `{
		"schemaVersion": "1.0",
		"machineId": "ebb9a2bb-9365-d34e-133f-8da0664e7366",
		"currentVersion": "3.20261128.1"
	}`, node.Annotations[annotation], "the version is IMAGE_VERSION's, not VERSION_ID's")

	client.ClearActions()
	require.NoError(t, publisher.Publish(t.Context()))

	for _, action := range client.Actions() {
		_, patched := action.(k8stesting.PatchAction)
		assert.False(t, patched, "an unchanged agent-info isn't written again")
	}

	publisher = hostFiles(t, client, "3.20261129.1")
	require.NoError(t, publisher.Publish(t.Context()))

	node, err = client.CoreV1().Nodes().Get(t.Context(), "acl-1", metav1.GetOptions{})
	require.NoError(t, err)
	assert.Contains(t, node.Annotations[annotation], `"currentVersion":"3.20261129.1"`, "a new version after a restart")
}

func TestPublishWithoutAnImageVersion(t *testing.T) {
	t.Parallel()

	// An image from before ACL set IMAGE_VERSION has only VERSION_ID, which
	// the agent doesn't report, so the node has no version to update from.
	client := fake.NewClientset(&corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "acl-1"}})
	publisher := hostFiles(t, client, "")

	require.NoError(t, publisher.Publish(t.Context()))

	node, err := client.CoreV1().Nodes().Get(t.Context(), "acl-1", metav1.GetOptions{})
	require.NoError(t, err)
	assert.JSONEq(t, `{
		"schemaVersion": "1.0",
		"machineId": "ebb9a2bb-9365-d34e-133f-8da0664e7366"
	}`, node.Annotations[annotation])
}

func TestPublishNeedsTheHostsFiles(t *testing.T) {
	t.Parallel()

	client := fake.NewClientset(&corev1.Node{ObjectMeta: metav1.ObjectMeta{Name: "acl-1"}})
	publisher := hostFiles(t, client, "3.20261128.1")
	publisher.MachineIDPath = filepath.Join(t.TempDir(), "machine-id")

	assert.Error(t, publisher.Publish(t.Context()), "the host agent hasn't bound the machine ID")
}
