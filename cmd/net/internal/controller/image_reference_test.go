// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"strings"
	"testing"

	"github.com/distribution/reference"
)

const testDigest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

func TestParseImageReference(t *testing.T) {
	tests := []struct {
		name        string
		ref         string
		want        imageReference
		wantVersion bool
	}{
		{
			name: "repository only",
			ref:  "registry.k8s.io/kube-proxy",
			want: imageReference{name: "registry.k8s.io/kube-proxy"},
		},
		{
			name:        "tag",
			ref:         "registry.k8s.io/kube-proxy:v1.34.2",
			want:        imageReference{name: "registry.k8s.io/kube-proxy", tag: "v1.34.2"},
			wantVersion: true,
		},
		{
			name:        "provider tag suffix",
			ref:         "mcr.microsoft.com/oss/v2/kubernetes/kube-proxy:v1.34.2-1",
			want:        imageReference{name: "mcr.microsoft.com/oss/v2/kubernetes/kube-proxy", tag: "v1.34.2-1"},
			wantVersion: true,
		},
		{
			name: "registry port is not a tag",
			ref:  "localhost:5000/kube-proxy",
			want: imageReference{name: "localhost:5000/kube-proxy"},
		},
		{
			name:        "registry port and tag",
			ref:         "localhost:5000/kube-proxy:v1.34.2",
			want:        imageReference{name: "localhost:5000/kube-proxy", tag: "v1.34.2"},
			wantVersion: true,
		},
		{
			name: "IPv6 registry with port",
			ref:  "[::1]:5000/kube-proxy",
			want: imageReference{name: "[::1]:5000/kube-proxy"},
		},
		{
			name: "uppercase registry host",
			ref:  "My.Registry.example/kube-proxy",
			want: imageReference{name: "My.Registry.example/kube-proxy"},
		},
		{
			name: "bare name",
			ref:  "kube-proxy",
			want: imageReference{name: "kube-proxy"},
		},
		{
			name:        "bare name with tag",
			ref:         "kube-proxy:v1",
			want:        imageReference{name: "kube-proxy", tag: "v1"},
			wantVersion: true,
		},
		{
			name: "the length limit covers only the repository path",
			ref:  "registry.k8s.io/" + strings.Repeat("a", reference.RepositoryNameTotalLengthMax),
			want: imageReference{name: "registry.k8s.io/" + strings.Repeat("a", reference.RepositoryNameTotalLengthMax)},
		},
		{
			name:        "digest",
			ref:         "registry.k8s.io/kube-proxy@" + testDigest,
			want:        imageReference{name: "registry.k8s.io/kube-proxy", digest: testDigest},
			wantVersion: true,
		},
		{
			name:        "tag and digest",
			ref:         "registry.k8s.io/kube-proxy:v1.34.2@" + testDigest,
			want:        imageReference{name: "registry.k8s.io/kube-proxy", tag: "v1.34.2", digest: testDigest},
			wantVersion: true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got, err := parseImageReference(tt.ref)
			if err != nil {
				t.Fatalf("parseImageReference(%q) error = %v", tt.ref, err)
			}

			if got != tt.want {
				t.Fatalf("parseImageReference(%q) = %+v, want %+v", tt.ref, got, tt.want)
			}

			if got.hasVersion() != tt.wantVersion {
				t.Fatalf("hasVersion() = %v, want %v", got.hasVersion(), tt.wantVersion)
			}
		})
	}
}

func TestParseImageReferenceRejectsMalformedReferences(t *testing.T) {
	tests := map[string]string{
		"empty":                        "",
		"empty tag":                    "registry.k8s.io/kube-proxy:",
		"empty digest":                 "registry.k8s.io/kube-proxy@",
		"short digest":                 "registry.k8s.io/kube-proxy@sha256:abc",
		"two digests":                  "registry.k8s.io/kube-proxy@" + testDigest + "@" + testDigest,
		"uppercase path":               "registry.k8s.io/Kube-Proxy",
		"trailing slash":               "registry.k8s.io/kube-proxy/",
		"empty path component":         "registry.k8s.io//kube-proxy",
		"empty registry host":          ":5000/kube-proxy",
		"leading space":                " registry.k8s.io/kube-proxy",
		"build metadata in tag":        "registry.k8s.io/kube-proxy:v1.34.2+k3s1",
		"tag starting with a dash":     "registry.k8s.io/kube-proxy:-v1",
		"repository path too long":     "registry.k8s.io/" + strings.Repeat("a", reference.RepositoryNameTotalLengthMax+1),
		"digest of the wrong length":   "registry.k8s.io/kube-proxy@sha256:0123456789abcdef0123456789abcdef",
		"uppercase digest":             "registry.k8s.io/kube-proxy@sha256:" + strings.Repeat("ABCDEF0123456789", 4),
		"unsupported digest algorithm": "registry.k8s.io/kube-proxy@md5:0123456789abcdef0123456789abcdef",
	}

	for name, ref := range tests {
		t.Run(name, func(t *testing.T) {
			if got, err := parseImageReference(ref); err == nil {
				t.Fatalf("parseImageReference(%q) = %+v, want an error", ref, got)
			}
		})
	}
}
