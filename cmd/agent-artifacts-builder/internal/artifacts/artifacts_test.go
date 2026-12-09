// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package artifacts

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	ocispec "github.com/opencontainers/image-spec/specs-go/v1"
	"github.com/stretchr/testify/require"
	"oras.land/oras-go/v2/content/file"

	"github.com/Azure/unbounded/internal/agentartifacts"
	"github.com/Azure/unbounded/pkg/agent/bootstrapartifacts"
)

func TestDownloadToFileUsesArtifactSourceRetry(t *testing.T) {
	var attempts atomic.Int32

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		if attempts.Add(1) == 1 {
			w.WriteHeader(http.StatusServiceUnavailable)

			return
		}

		_, _ = w.Write([]byte("artifact-data"))
	}))
	defer server.Close()

	dest := filepath.Join(t.TempDir(), "artifact")
	require.NoError(t, downloadToFile(t.Context(), server.URL, dest))
	require.EqualValues(t, 2, attempts.Load())

	got, err := os.ReadFile(dest)
	require.NoError(t, err)
	require.Equal(t, "artifact-data", string(got))
}

func TestNewPlan(t *testing.T) {
	plan, err := NewPlan(Options{
		OutputDir: t.TempDir(),
		Manifest: bootstrapartifacts.Manifest{
			Versions: bootstrapartifacts.Versions{
				Kubernetes: "1.34.2",
				Containerd: "2.1.8",
				Runc:       "1.5.0",
				CNI:        "1.5.1",
				Crictl:     "1.34.0",
				CoreDNS:    "1.12.3",
			},
		},
		Architectures: []string{"amd64"},
	})
	require.NoError(t, err)

	require.Equal(t, bootstrapartifacts.Manifest{
		SchemaVersion: 1,
		Versions: bootstrapartifacts.Versions{
			Kubernetes: "v1.34.2",
			Containerd: "2.1.8",
			Runc:       "1.5.0",
			CNI:        "1.5.1",
			Crictl:     "1.34.0",
			CoreDNS:    "1.12.3",
		},
		ContainerImages: []string{},
	}, plan.Manifest)

	artifactsByPath := map[string]Artifact{}
	for _, artifact := range plan.Artifacts {
		artifactsByPath[artifact.Path] = artifact
	}

	require.Contains(t, artifactsByPath, "kubernetes/v1.34.2/bin/linux/amd64/kubelet")
	require.Contains(t, artifactsByPath, "kubernetes/v1.34.2/bin/linux/amd64/kubelet.sha256")
	containerd := artifactsByPath["containerd/v2.1.8/containerd-2.1.8-linux-amd64.tar.gz"]
	runc := artifactsByPath["runc/v1.5.0/runc.amd64"]
	cni := artifactsByPath["cni/v1.5.1/cni-plugins-linux-amd64-v1.5.1.tgz"]
	crictl := artifactsByPath["crictl/v1.34.0/crictl-v1.34.0-linux-amd64.tar.gz"]
	coreDNS := artifactsByPath["coredns/v1.12.3/bin/linux/amd64/coredns"]

	require.True(t, containerd.GenerateChecksum)
	require.True(t, runc.GenerateChecksum)
	require.True(t, cni.GenerateChecksum)
	require.True(t, crictl.GenerateChecksum)
	require.True(t, coreDNS.GenerateChecksum)
	require.Equal(t, "coredns", coreDNS.ExtractFile)
	require.Equal(t,
		"https://dl.k8s.io/v1.34.2/bin/linux/amd64/kubelet",
		artifactsByPath["kubernetes/v1.34.2/bin/linux/amd64/kubelet"].URL,
	)
}

// TestNewPlanACRProvider verifies the bundle producer materializes the stock ACR
// credential provider when the manifest records a version for it, and omits it
// when the manifest does not (so existing non-managed bundles keep working). The
// producer must download the provider at the manifest's version for the
// requested architecture and materialize it at the bundle path the agent's
// offline resolver reads, with a generated checksum.
func TestNewPlanACRProvider(t *testing.T) {
	// A manifest that records the ACR provider version must plan the provider
	// binary (and its checksum) at the bundle path for the requested arch.
	with, err := NewPlan(Options{
		OutputDir: t.TempDir(),
		Manifest: bootstrapartifacts.Manifest{
			Versions: bootstrapartifacts.Versions{
				Kubernetes:  "1.34.2",
				Containerd:  "2.1.8",
				Runc:        "1.5.0",
				CNI:         "1.5.1",
				Crictl:      "1.34.0",
				ACRProvider: "v1.36.0",
			},
		},
		Architectures: []string{"amd64"},
	})
	require.NoError(t, err)
	require.Equal(t, "1.36.0", with.Manifest.Versions.ACRProvider)

	providerPath := bootstrapartifacts.ACRProviderArtifactPath("1.36.0", "amd64")
	provider := findArtifactByPath(t, with.Artifacts, providerPath)
	require.True(t, provider.GenerateChecksum, "the ACR provider must be checksummed like the other node binaries")
	require.Equal(t,
		"https://github.com/kubernetes-sigs/cloud-provider-azure/releases/download/v1.36.0/azure-acr-credential-provider-linux-amd64",
		provider.URL,
	)
	// The provider is a plain binary (not an archive): it is downloaded as a
	// file and its checksum is generated at materialization, like runc.
	require.Empty(t, provider.ExtractFile)

	// A manifest that does not record the ACR provider must NOT plan the
	// provider or its checksum: existing non-managed bundles stay compatible.
	without, err := NewPlan(Options{
		OutputDir: t.TempDir(),
		Manifest: bootstrapartifacts.Manifest{
			Versions: bootstrapartifacts.Versions{
				Kubernetes: "1.34.2",
				Containerd: "2.1.8",
				Runc:       "1.5.0",
				CNI:        "1.5.1",
				Crictl:     "1.34.0",
			},
		},
		Architectures: []string{"amd64"},
	})
	require.NoError(t, err)
	require.Empty(t, without.Manifest.Versions.ACRProvider)

	for _, p := range artifactPaths(without.Artifacts) {
		require.NotContains(t, p, "acr-provider", "bundles without an ACR provider version must not plan the provider")
	}

	// Agents verify only the pinned release, so another one is refused.
	_, err = NewPlan(Options{
		OutputDir: t.TempDir(),
		Manifest: bootstrapartifacts.Manifest{
			Versions: bootstrapartifacts.Versions{
				Kubernetes:  "1.34.2",
				Containerd:  "2.1.8",
				Runc:        "1.5.0",
				CNI:         "1.5.1",
				Crictl:      "1.34.0",
				ACRProvider: "v1.35.0",
			},
		},
		Architectures: []string{"amd64"},
	})
	require.ErrorContains(t, err, "ACR credential provider version 1.35.0 is not supported")
}

// findArtifactByPath returns the artifact with the given path, failing the test
// if it is absent.
func findArtifactByPath(t *testing.T, artifacts []Artifact, path string) Artifact {
	t.Helper()

	for _, a := range artifacts {
		if a.Path == path {
			return a
		}
	}

	require.FailNow(t, "artifact not found", "path", path)

	return Artifact{}
}

// artifactPaths returns the set of artifact paths in a plan.
func artifactPaths(artifacts []Artifact) []string {
	out := make([]string, 0, len(artifacts))

	for _, a := range artifacts {
		out = append(out, a.Path)
	}

	return out
}

func TestNewPlanUsesDefaultManifestFromKubernetesVersion(t *testing.T) {
	plan, err := NewPlan(Options{
		OutputDir:         t.TempDir(),
		KubernetesVersion: "1.34.2",
		Architectures:     []string{"amd64"},
	})
	require.NoError(t, err)
	require.Equal(t, []ContainerImageArchive{
		{
			ImageTag: "mcr.microsoft.com/oss/v2/kubernetes/kube-proxy:v1.34.2",
			Arch:     "amd64",
			Path:     "container-images/amd64/mcr.microsoft.com_oss_v2_kubernetes_kube-proxy_v1.34.2-3a45ebd35773.tar",
		},
		{
			ImageTag: "mcr.microsoft.com/oss/v2/kubernetes/pause:3.9",
			Arch:     "amd64",
			Path:     "container-images/amd64/mcr.microsoft.com_oss_v2_kubernetes_pause_3.9-a68ffa05fa78.tar",
		},
	}, plan.ContainerImages)
	require.Equal(t, bootstrapartifacts.Manifest{
		SchemaVersion: 1,
		Versions: bootstrapartifacts.Versions{
			Kubernetes: "v1.34.2",
			Containerd: "2.3.7",
			Runc:       "1.5.0",
			CNI:        "1.5.1",
			Crictl:     "1.34.0",
			CoreDNS:    "1.12.3",
		},
		ContainerImages: agentartifacts.DefaultContainerImages("v1.34.2"),
	}, plan.Manifest)
	require.Contains(t, artifactPaths(plan.Artifacts), "containerd/v2.3.7/containerd-2.3.7-linux-amd64.tar.gz")
}

func TestNewPlanLoadsManifestFile(t *testing.T) {
	dir := t.TempDir()
	manifestPath := filepath.Join(dir, "manifest.json")
	require.NoError(t, writeManifest(dir, bootstrapartifacts.Manifest{
		Versions: bootstrapartifacts.Versions{
			Kubernetes: "v1.34.2",
			Containerd: "2.1.8",
			Runc:       "1.5.0",
			CNI:        "1.5.1",
			Crictl:     "1.34.0",
		},
	}))

	plan, err := NewPlan(Options{
		OutputDir:     t.TempDir(),
		ManifestPath:  manifestPath,
		Architectures: []string{"amd64"},
	})
	require.NoError(t, err)
	require.Equal(t, "v1.34.2", plan.Manifest.Versions.Kubernetes)
}

func TestWriteManifestOmitsV1SchemaVersion(t *testing.T) {
	dir := t.TempDir()
	require.NoError(t, writeManifest(dir, bootstrapartifacts.Manifest{
		SchemaVersion: 1,
		Versions: bootstrapartifacts.Versions{
			Kubernetes: "v1.34.2",
			Containerd: "2.1.8",
			Runc:       "1.5.0",
			CNI:        "1.5.1",
			Crictl:     "1.34.0",
		},
	}))

	data, err := os.ReadFile(filepath.Join(dir, bootstrapartifacts.ManifestFileName))
	require.NoError(t, err)
	require.NotContains(t, string(data), "schemaVersion")
}

func TestMaterializeBundleLegalFiles(t *testing.T) {
	repositoryRoot := t.TempDir()
	outputDir := t.TempDir()
	require.NoError(t, os.WriteFile(filepath.Join(repositoryRoot, bundleLicenseFileName), []byte("project license\n"), 0o644))
	require.NoError(t, os.WriteFile(filepath.Join(repositoryRoot, bundleNoticeFileName), []byte("third-party notices\n"), 0o644))

	require.NoError(t, materializeBundleLegalFiles(repositoryRoot, outputDir))

	license, err := os.ReadFile(filepath.Join(outputDir, bundleLicenseFileName))
	require.NoError(t, err)
	require.Equal(t, "project license\n", string(license))

	notice, err := os.ReadFile(filepath.Join(outputDir, bundleNoticeFileName))
	require.NoError(t, err)
	require.Equal(t, "third-party notices\n", string(notice))
}

func TestBuildRequiresLegalFilesForDistribution(t *testing.T) {
	err := Build(context.Background(), slog.Default(), Options{
		OutputDir:         t.TempDir(),
		ArchivePath:       filepath.Join(t.TempDir(), "bundle.tar.gz"),
		KubernetesVersion: "v1.34.2",
	})
	require.ErrorContains(t, err, "legal files dir is required")
}

func TestValidatePulledBundle(t *testing.T) {
	dir := t.TempDir()
	manifest := bootstrapartifacts.Manifest{
		SchemaVersion: 1,
		Versions: bootstrapartifacts.Versions{
			Kubernetes: "v1.34.2",
			Containerd: "2.1.8",
			Runc:       "1.5.0",
			CNI:        "1.5.1",
			Crictl:     "1.34.0",
		},
	}
	require.NoError(t, writeManifest(dir, manifest))
	require.NoError(t, os.WriteFile(filepath.Join(dir, "LICENSE"), []byte("project license"), 0o644))
	require.NoError(t, os.WriteFile(filepath.Join(dir, "NOTICE"), []byte("third-party notices"), 0o644))

	plan, err := NewPlan(Options{OutputDir: dir, Manifest: manifest, Architectures: []string{"amd64"}})
	require.NoError(t, err)

	for _, artifact := range plan.Artifacts {
		if strings.HasSuffix(artifact.Path, ".sha256") {
			continue
		}

		path := filepath.Join(dir, filepath.FromSlash(artifact.Path))
		require.NoError(t, os.MkdirAll(filepath.Dir(path), 0o755))
		require.NoError(t, os.WriteFile(path, []byte("content for "+artifact.Path), 0o644))

		if artifact.GenerateChecksum || artifact.Name == "kubelet" || artifact.Name == "kubectl" || artifact.Name == "kube-proxy" {
			require.NoError(t, writeGeneratedChecksum(path))
		}
	}

	workingDir, err := os.Getwd()
	require.NoError(t, err)

	relativeDir, err := filepath.Rel(workingDir, dir)
	require.NoError(t, err)
	require.NoError(t, validateBundle(relativeDir))
}

func TestValidatePulledBundleRequiresLegalFiles(t *testing.T) {
	dir := t.TempDir()
	manifest := bootstrapartifacts.Manifest{
		SchemaVersion: 1,
		Versions: bootstrapartifacts.Versions{
			Kubernetes: "v1.34.2",
			Containerd: "2.1.8",
			Runc:       "1.5.0",
			CNI:        "1.5.1",
			Crictl:     "1.34.0",
		},
	}
	require.NoError(t, writeManifest(dir, manifest))

	plan, err := NewPlan(Options{OutputDir: dir, Manifest: manifest, Architectures: []string{"amd64"}})
	require.NoError(t, err)

	for _, artifact := range plan.Artifacts {
		if strings.HasSuffix(artifact.Path, ".sha256") {
			continue
		}

		artifactPath := filepath.Join(dir, filepath.FromSlash(artifact.Path))
		require.NoError(t, os.MkdirAll(filepath.Dir(artifactPath), 0o755))
		require.NoError(t, os.WriteFile(artifactPath, []byte("content"), 0o644))

		if artifact.GenerateChecksum || artifact.Name == "kubelet" || artifact.Name == "kubectl" || artifact.Name == "kube-proxy" {
			require.NoError(t, writeGeneratedChecksum(artifactPath))
		}
	}

	err = validateBundle(dir)
	require.ErrorContains(t, err, "missing LICENSE, NOTICE")
}

func TestValidatePulledBundleDetectsContentMismatch(t *testing.T) {
	dir := t.TempDir()
	require.NoError(t, writeManifest(dir, bootstrapartifacts.Manifest{
		SchemaVersion: 1,
		Versions: bootstrapartifacts.Versions{
			Kubernetes: "v1.34.2",
			Containerd: "2.1.8",
			Runc:       "1.5.0",
			CNI:        "1.5.1",
			Crictl:     "1.34.0",
		},
	}))

	err := validateBundle(dir)
	require.ErrorContains(t, err, "read Kubernetes artifact architecture dir")
}

func TestPackPlatformManifestIncludesOnlyOneArchitecture(t *testing.T) {
	dir := t.TempDir()
	manifest := bootstrapartifacts.Manifest{
		SchemaVersion: 1,
		Versions: bootstrapartifacts.Versions{
			Kubernetes: "v1.34.2",
			Containerd: "2.1.8",
			Runc:       "1.5.0",
			CNI:        "1.5.1",
			Crictl:     "1.34.0",
		},
	}
	require.NoError(t, writeManifest(dir, manifest))
	require.NoError(t, os.WriteFile(filepath.Join(dir, "LICENSE"), []byte("project license"), 0o644))
	require.NoError(t, os.WriteFile(filepath.Join(dir, "NOTICE"), []byte("third-party notices"), 0o644))

	for _, arch := range []string{"amd64", "arm64"} {
		plan, err := NewPlan(Options{OutputDir: dir, Manifest: manifest, Architectures: []string{arch}})
		require.NoError(t, err)

		for _, artifact := range plan.Artifacts {
			path := filepath.Join(dir, filepath.FromSlash(artifact.Path))
			require.NoError(t, os.MkdirAll(filepath.Dir(path), 0o755))
			require.NoError(t, os.WriteFile(path, []byte("content for "+artifact.Path), 0o644))

			if artifact.GenerateChecksum {
				require.NoError(t, writeGeneratedChecksum(path))
			}
		}
	}

	store, err := file.New(dir)
	require.NoError(t, err)

	defer store.Close() //nolint:errcheck // test cleanup

	desc, err := packPlatformManifest(t.Context(), store, manifest, "amd64", map[string]ocispec.Descriptor{})
	require.NoError(t, err)
	require.Equal(t, "linux", desc.Platform.OS)
	require.Equal(t, "amd64", desc.Platform.Architecture)

	rc, err := store.Fetch(t.Context(), desc)
	require.NoError(t, err)

	defer rc.Close() //nolint:errcheck // test cleanup

	var ociManifest ocispec.Manifest
	require.NoError(t, json.NewDecoder(rc).Decode(&ociManifest))

	layerTitles := map[string]struct{}{}
	for _, layer := range ociManifest.Layers {
		layerTitles[layer.Annotations[ocispec.AnnotationTitle]] = struct{}{}
	}

	require.Contains(t, layerTitles, "kubernetes/v1.34.2/bin/linux/amd64/kubelet")
	require.NotContains(t, layerTitles, "kubernetes/v1.34.2/bin/linux/arm64/kubelet")
	require.Contains(t, layerTitles, "containerd/v2.1.8/containerd-2.1.8-linux-amd64.tar.gz")
	require.NotContains(t, layerTitles, "containerd/v2.1.8/containerd-2.1.8-linux-arm64.tar.gz")
	require.Contains(t, layerTitles, ManifestFileName)
	require.Contains(t, layerTitles, "LICENSE")
	require.Contains(t, layerTitles, "NOTICE")
}

func TestWriteGeneratedChecksum(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "artifact.bin")
	content := []byte("artifact content")
	require.NoError(t, os.WriteFile(path, content, 0o644))

	require.NoError(t, writeGeneratedChecksum(path))

	checksum, err := os.ReadFile(path + ".sha256")
	require.NoError(t, err)
	require.Equal(t, fmt.Sprintf("%x  artifact.bin\n", sha256.Sum256(content)), string(checksum))
}

func TestNewPlanRequiresManifestVersions(t *testing.T) {
	_, err := NewPlan(Options{OutputDir: t.TempDir()})
	require.ErrorContains(t, err, "manifest is missing required fields")
}
