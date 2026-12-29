// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package goalstates

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"testing"

	"github.com/stretchr/testify/require"

	"github.com/Azure/unbounded/pkg/agent/bootstrapartifacts"
	"github.com/Azure/unbounded/pkg/agent/config"
)

func TestResolveDownloadOverridesWithOfflineArtifacts(t *testing.T) {
	root := writeGoalStateOfflineBundle(t, OfflineArtifactManifest{
		Versions: OfflineArtifactVersions{
			Kubernetes: "v1.34.2",
			Containerd: "2.1.8",
			Runc:       "1.5.0",
			CNI:        "1.5.1",
			Crictl:     "1.34.0",
			CoreDNS:    "1.12.3",
		},
		ContainerImages: []string{SandboxImage, KubeProxyImage("v1.34.2")},
	})

	cfg := &config.AgentConfig{
		MachineName: "machine-1",
		NodeName:    "node-1",
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
			ClusterDNS:   "10.96.0.10",
			Version:      "1.34.2",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
		OfflineArtifacts: &config.AgentOfflineArtifacts{
			Source: root,
		},
	}

	downloads, containerImageArchives, err := ResolveDownloadOverridesWithOfflineArtifacts(context.Background(), cfg, &DownloadOverrides{
		Runc: &DownloadSource{BaseURL: "https://ignored.example.test/runc"},
	})
	require.NoError(t, err)
	require.NotNil(t, downloads)
	assertOfflineArtifactDownloads(t, downloads)
	require.NotNil(t, containerImageArchives)
	require.Contains(t, containerImageArchives.HostDir, ContainerImageArchiveHostSourceDir)
	require.Len(t, containerImageArchives.URLs, 2)
	require.Contains(t, containerImageArchives.URLs[0], "file://")

	got, err := ResolveMachine(discardLogger(), cfg, "kube1", downloads)
	require.NoError(t, err)
	require.Equal(t, SandboxImage, got.NodeStart.Containerd.SandboxImage)
	require.Same(t, downloads, got.RootFS.Downloads)
}

func assertOfflineArtifactDownloads(t *testing.T, downloads *DownloadOverrides) {
	t.Helper()

	require.Equal(t, "1.5.0", downloads.Runc.Version)
	require.Equal(t, "1.12.3", downloads.CoreDNS.Version)
	require.Contains(t, downloads.CoreDNS.URL, "coredns/v%s/bin/linux/%s/coredns")
	require.Contains(t, downloads.Runc.URL, "file://")
	require.NotContains(t, downloads.Runc.URL, "ignored")
}

func TestResolveMachineMirrorsRegistryReferences(t *testing.T) {
	cfg := &config.AgentConfig{
		MachineName: "machine-1",
		NodeName:    "node-1",
		Cluster: config.AgentClusterConfig{
			CaCertBase64: "Y2EtYnl0ZXM=",
			ClusterDNS:   "10.96.0.10",
			Version:      "1.34.2",
		},
		Kubelet: config.AgentKubeletConfig{
			ApiServer: "https://api.example.com",
		},
		OCIImage:       "ghcr.io/azure/agent-ubuntu2404:v20261031",
		RegistryMirror: "http://10.0.0.1:5000/",
	}

	got, err := ResolveMachine(discardLogger(), cfg, "kube1", nil)
	require.NoError(t, err)
	require.Equal(t, "10.0.0.1:5000/ghcr.io/azure/agent-ubuntu2404:v20261031", got.RootFS.OCIImage)
	require.Equal(t, "http://10.0.0.1:5000/", got.NodeStart.RegistryMirror)

	source, err := resolveOfflineArtifactSource(
		cfg,
		"oci://ghcr.io/azure/unbounded-bootstrap:{{ .KubernetesVersion }}",
		"v1.34.2",
	)
	require.NoError(t, err)
	require.Equal(t, "oci://10.0.0.1:5000/ghcr.io/azure/unbounded-bootstrap:v1.34.2", source)
}

// TestResolveDownloadOverridesACRProvider verifies the offline resolver wires
// the ACR credential provider into the download overrides when the bundle
// manifest records a version for it, and leaves it nil (falling back to the
// public upstream) when the bundle does not carry the provider. This is the
// air-gapped managed-auth path: the provider must download from the mirror, not
// from public GitHub, when the bundle supports it.
func TestResolveDownloadOverridesACRProvider(t *testing.T) {
	t.Parallel()

	base := func(acrProvider string) *DownloadOverrides {
		root := writeGoalStateOfflineBundle(t, OfflineArtifactManifest{
			Versions: OfflineArtifactVersions{
				Kubernetes:  "v1.34.2",
				Containerd:  "2.1.8",
				Runc:        "1.5.0",
				CNI:         "1.5.1",
				Crictl:      "1.34.0",
				ACRProvider: acrProvider,
			},
		})

		cfg := &config.AgentConfig{
			Cluster:          config.AgentClusterConfig{Version: "1.34.2"},
			OfflineArtifacts: &config.AgentOfflineArtifacts{Source: root},
		}

		downloads, _, err := ResolveDownloadOverridesWithOfflineArtifacts(context.Background(), cfg, nil)
		require.NoError(t, err)

		return downloads
	}

	// A bundle that records the provider version wires it into the overrides
	// with a mirror (file://) URL and the pinned version.
	with := base("v1.36.0")
	require.NotNil(t, with.ACRProvider, "bundle with an acrProvider version must set the ACRProvider override")
	require.Equal(t, "1.36.0", with.ACRProvider.Version)
	require.Contains(t, with.ACRProvider.URL, "file://")
	require.Contains(t, with.ACRProvider.URL, "acr-provider/v1.36.0/azure-acr-credential-provider-linux-")

	// A bundle without the provider leaves the override nil so the download
	// falls back to the public upstream release.
	without := base("")
	require.Nil(t, without.ACRProvider, "bundle without an acrProvider version must not set the override")
}

// TestBootstrapArtifactsACRProviderPath verifies the bundle path helpers: the
// concrete path fills in the architecture, the URL template leaves a %s for it,
// and RequiredPaths includes the provider only when the manifest records a
// version for it (so existing bundles that omit it keep working).
func TestBootstrapArtifactsACRProviderPath(t *testing.T) {
	t.Parallel()

	const version = "v1.36.0"

	tmpl := bootstrapartifacts.ACRProviderArtifactURLTemplate(version)
	require.Equal(t, "acr-provider/v1.36.0/azure-acr-credential-provider-linux-%s", tmpl)

	require.Equal(t, "acr-provider/v1.36.0/azure-acr-credential-provider-linux-arm64", bootstrapartifacts.ACRProviderArtifactPath(version, "arm64"))

	// RequiredPaths includes the provider (and its sha256) only when the
	// manifest version is set.
	withProvider := bootstrapartifacts.RequiredPaths(bootstrapartifacts.Manifest{
		Versions: bootstrapartifacts.Versions{Kubernetes: "v1.34.2", Containerd: "2.1.8", Runc: "1.5.0", CNI: "1.5.1", Crictl: "1.34.0", ACRProvider: "v1.36.0"},
	}, "linux", "arm64")
	require.Contains(t, withProvider, "acr-provider/v1.36.0/azure-acr-credential-provider-linux-arm64")
	require.Contains(t, withProvider, "acr-provider/v1.36.0/azure-acr-credential-provider-linux-arm64.sha256")

	withoutProvider := bootstrapartifacts.RequiredPaths(bootstrapartifacts.Manifest{
		Versions: bootstrapartifacts.Versions{Kubernetes: "v1.34.2", Containerd: "2.1.8", Runc: "1.5.0", CNI: "1.5.1", Crictl: "1.34.0"},
	}, "linux", "arm64")
	for _, p := range withoutProvider {
		require.NotContains(t, p, "acr-provider", "bundles without an acrProvider version must not require the provider")
	}
}

func TestResolveDownloadOverridesWithOfflineArtifactsNoopWithoutOfflineConfig(t *testing.T) {
	t.Parallel()

	input := &DownloadOverrides{Runc: &DownloadSource{BaseURL: "https://example.test/runc"}}

	got, containerImageArchives, err := ResolveDownloadOverridesWithOfflineArtifacts(context.Background(), &config.AgentConfig{}, input)
	require.NoError(t, err)
	require.Same(t, input, got)
	require.NotNil(t, containerImageArchives)
	require.Equal(t, filepath.Join(ContainerImageArchiveHostSourceDir, "empty"), containerImageArchives.HostDir)
	require.Empty(t, containerImageArchives.URLs)
}

func TestResolveOfflineArtifacts(t *testing.T) {
	root := writeGoalStateOfflineBundle(t, OfflineArtifactManifest{
		Versions: OfflineArtifactVersions{
			Kubernetes: "v1.34.2",
			Containerd: "2.1.8",
			Runc:       "1.5.0",
			CNI:        "1.5.1",
			Crictl:     "1.34.0",
		},
		ContainerImages: []string{"mcr.microsoft.com/oss/kubernetes/pause:3.9"},
	})

	resolved, err := resolveOfflineArtifacts(
		context.Background(),
		&config.AgentConfig{Cluster: config.AgentClusterConfig{Version: "1.34.2"}},
		&config.AgentOfflineArtifacts{Source: root},
	)
	require.NoError(t, err)
	require.Equal(t, root, resolved.SourceRoot)
	require.Equal(t, "v1.34.2", resolved.Manifest.Versions.Kubernetes)
	require.Equal(t, []string{"mcr.microsoft.com/oss/kubernetes/pause:3.9"}, resolved.Manifest.ContainerImages)
}

func TestResolveOfflineArtifactsRendersStrictTemplate(t *testing.T) {
	root := writeGoalStateOfflineBundle(t, OfflineArtifactManifest{Versions: OfflineArtifactVersions{
		Kubernetes: "v1.34.2",
		Containerd: "2.1.8",
		Runc:       "1.5.0",
		CNI:        "1.5.1",
		Crictl:     "1.34.0",
	}})
	parent := filepath.Dir(root)

	cfg := &config.AgentConfig{Cluster: config.AgentClusterConfig{Version: "1.34.2"}}
	resolved, err := resolveOfflineArtifacts(context.Background(), cfg, &config.AgentOfflineArtifacts{Source: filepath.Join(parent, "{{ .KubernetesVersion }}")})
	require.NoError(t, err)
	require.Equal(t, root, resolved.SourceRoot)

	_, err = resolveOfflineArtifacts(context.Background(), cfg, &config.AgentOfflineArtifacts{Source: filepath.Join(parent, "{{ .Typo }}")})
	require.ErrorContains(t, err, "render OfflineArtifacts.Source template")
}

func TestResolveOfflineArtifactsRequiresCoreDNSWhenLocalDNSEnabled(t *testing.T) {
	root := writeGoalStateOfflineBundle(t, OfflineArtifactManifest{Versions: OfflineArtifactVersions{
		Kubernetes: "v1.34.2",
		Containerd: "2.1.8",
		Runc:       "1.5.0",
		CNI:        "1.5.1",
		Crictl:     "1.34.0",
	}})

	_, err := resolveOfflineArtifacts(
		t.Context(),
		&config.AgentConfig{
			Cluster:  config.AgentClusterConfig{Version: "1.34.2"},
			LocalDNS: &config.AgentLocalDNSConfig{Enabled: true},
		},
		&config.AgentOfflineArtifacts{Source: root},
	)
	require.ErrorContains(t, err, "versions.coredns is required")
}

func TestResolveOfflineArtifactsRejectsVersionMismatch(t *testing.T) {
	root := writeGoalStateOfflineBundle(t, OfflineArtifactManifest{Versions: OfflineArtifactVersions{
		Kubernetes: "v1.34.2",
		Containerd: "2.1.8",
		Runc:       "1.5.0",
		CNI:        "1.5.1",
		Crictl:     "1.34.0",
	}})

	_, err := resolveOfflineArtifacts(
		context.Background(),
		&config.AgentConfig{Cluster: config.AgentClusterConfig{Version: "1.35.0"}},
		&config.AgentOfflineArtifacts{Source: root},
	)
	require.ErrorContains(t, err, "does not match Cluster.Version")
}

func TestResolveOfflineArtifactsRejectsRuntimeConflict(t *testing.T) {
	root := writeGoalStateOfflineBundle(t, OfflineArtifactManifest{Versions: OfflineArtifactVersions{
		Kubernetes: "v1.34.2",
		Containerd: "2.1.8",
		Runc:       "1.5.0",
		CNI:        "1.5.1",
		Crictl:     "1.34.0",
	}})

	_, err := resolveOfflineArtifacts(
		context.Background(),
		&config.AgentConfig{
			Cluster: config.AgentClusterConfig{Version: "1.34.2"},
			CRI:     config.CRIConfig{Containerd: config.ContainerdConfig{Version: "2.1.9"}},
		},
		&config.AgentOfflineArtifacts{Source: root},
	)
	require.ErrorContains(t, err, "conflicts with offline manifest")
}

func TestResolveOfflineArtifactsRequiresExistingFiles(t *testing.T) {
	root := writeGoalStateOfflineBundle(t, OfflineArtifactManifest{Versions: OfflineArtifactVersions{
		Kubernetes: "v1.34.2",
		Containerd: "2.1.8",
		Runc:       "1.5.0",
		CNI:        "1.5.1",
		Crictl:     "1.34.0",
	}})
	require.NoError(t, os.Remove(filepath.Join(root, "runc", "v1.5.0", "runc."+runtime.GOARCH)))

	_, err := resolveOfflineArtifacts(
		context.Background(),
		&config.AgentConfig{Cluster: config.AgentClusterConfig{Version: "1.34.2"}},
		&config.AgentOfflineArtifacts{Source: root},
	)
	require.ErrorContains(t, err, "is missing or is not a regular file")
}

func TestResolveOfflineArtifactsRejectsNonRegularRequiredFile(t *testing.T) {
	root := writeGoalStateOfflineBundle(t, OfflineArtifactManifest{Versions: OfflineArtifactVersions{
		Kubernetes: "v1.34.2",
		Containerd: "2.1.8",
		Runc:       "1.5.0",
		CNI:        "1.5.1",
		Crictl:     "1.34.0",
	}})
	runcPath := filepath.Join(root, "runc", "v1.5.0", "runc."+runtime.GOARCH)
	require.NoError(t, os.Remove(runcPath))
	require.NoError(t, os.Mkdir(runcPath, 0o755))

	_, err := resolveOfflineArtifacts(
		context.Background(),
		&config.AgentConfig{Cluster: config.AgentClusterConfig{Version: "1.34.2"}},
		&config.AgentOfflineArtifacts{Source: root},
	)
	require.ErrorContains(t, err, "is missing or is not a regular file")
}

func writeGoalStateOfflineBundle(t *testing.T, manifest OfflineArtifactManifest) string {
	t.Helper()

	root := filepath.Join(t.TempDir(), normalizeKubernetesVersion(manifest.Versions.Kubernetes))
	manifest.SchemaVersion = 1
	manifest.Versions.Kubernetes = normalizeKubernetesVersion(manifest.Versions.Kubernetes)
	manifest.Versions.Containerd = stripLeadingV(manifest.Versions.Containerd)
	manifest.Versions.Runc = stripLeadingV(manifest.Versions.Runc)
	manifest.Versions.CNI = stripLeadingV(manifest.Versions.CNI)
	manifest.Versions.Crictl = stripLeadingV(manifest.Versions.Crictl)

	data, err := json.Marshal(manifest)
	require.NoError(t, err)
	require.NoError(t, os.MkdirAll(root, 0o755))
	require.NoError(t, os.WriteFile(filepath.Join(root, OfflineArtifactManifestFileName), data, 0o644))

	paths := offlineArtifactPaths(manifest, runtime.GOARCH)
	for _, path := range paths {
		if path == OfflineArtifactManifestFileName {
			continue
		}

		fullPath := filepath.Join(root, filepath.FromSlash(path))
		require.NoError(t, os.MkdirAll(filepath.Dir(fullPath), 0o755))
		require.NoError(t, os.WriteFile(fullPath, []byte("test"), 0o644))
	}

	return root
}
