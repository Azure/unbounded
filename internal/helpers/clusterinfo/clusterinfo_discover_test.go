// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package clusterinfo

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"k8s.io/client-go/kubernetes/fake"
)

func TestKubeServiceHostEndpoint(t *testing.T) {
	for _, tc := range []struct {
		name    string
		host    string
		portEnv map[string]string
		want    string
		wantOK  bool
	}{
		{
			name:    "external FQDN with https port",
			host:    "my-aks-dns-abcd1234.hcp.eastus.azmk8s.io",
			portEnv: map[string]string{"KUBERNETES_SERVICE_PORT_HTTPS": "443"},
			want:    "https://my-aks-dns-abcd1234.hcp.eastus.azmk8s.io:443",
			wantOK:  true,
		},
		{
			name:   "external FQDN defaults to 443 when no port env",
			host:   "control-plane.example.com",
			want:   "https://control-plane.example.com:443",
			wantOK: true,
		},
		{
			name:    "external FQDN falls back to KUBERNETES_SERVICE_PORT",
			host:    "control-plane.example.com",
			portEnv: map[string]string{"KUBERNETES_SERVICE_PORT": "6443"},
			want:    "https://control-plane.example.com:6443",
			wantOK:  true,
		},
		{
			name:   "empty host rejected",
			host:   "",
			wantOK: false,
		},
		{
			name:   "IPv4 ClusterIP rejected",
			host:   "10.0.0.1",
			wantOK: false,
		},
		{
			name:   "IPv6 ClusterIP rejected",
			host:   "fd00::1",
			wantOK: false,
		},
		{
			name:   "in-cluster service DNS rejected",
			host:   "kubernetes.default.svc",
			wantOK: false,
		},
		{
			name:   "in-cluster service FQDN rejected",
			host:   "kubernetes.default.svc.cluster.local",
			wantOK: false,
		},
		{
			name:   "bare kubernetes rejected",
			host:   "kubernetes",
			wantOK: false,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// Clear the port envs by default; set per-case below.
			t.Setenv("KUBERNETES_SERVICE_PORT_HTTPS", "")
			t.Setenv("KUBERNETES_SERVICE_PORT", "")
			t.Setenv("KUBERNETES_SERVICE_HOST", tc.host)

			for k, v := range tc.portEnv {
				t.Setenv(k, v)
			}

			got, ok := kubeServiceHostEndpoint()
			if ok != tc.wantOK {
				t.Fatalf("ok = %v, want %v (got %q)", ok, tc.wantOK, got)
			}

			if ok && got != tc.want {
				t.Fatalf("endpoint = %q, want %q", got, tc.want)
			}
		})
	}
}

func TestReadInClusterCA(t *testing.T) {
	t.Run("reads mounted CA", func(t *testing.T) {
		path := filepath.Join(t.TempDir(), "ca.crt")
		if err := os.WriteFile(path, []byte("test-ca"), 0o600); err != nil {
			t.Fatalf("write CA: %v", err)
		}

		got, err := readCA(path)
		if err != nil {
			t.Fatalf("readCA: %v", err)
		}

		if string(got) != "test-ca" {
			t.Fatalf("CA = %q, want test-ca", got)
		}
	})

	t.Run("missing file errors", func(t *testing.T) {
		if _, err := readCA(filepath.Join(t.TempDir(), "absent.crt")); err == nil {
			t.Fatal("readCA: expected error for missing file, got nil")
		}
	})

	t.Run("empty file errors", func(t *testing.T) {
		path := filepath.Join(t.TempDir(), "empty.crt")
		if err := os.WriteFile(path, nil, 0o600); err != nil {
			t.Fatalf("write CA: %v", err)
		}

		if _, err := readCA(path); err == nil {
			t.Fatal("readCA: expected error for empty file, got nil")
		}
	})
}

func TestReadInClusterCAUsesTheKubeletMount(t *testing.T) {
	if _, err := os.Stat(inClusterCAPath); err == nil {
		t.Skip("running in a pod: the kubelet CA mount exists")
	}

	_, err := ReadInClusterCA()
	if err == nil || !strings.Contains(err.Error(), inClusterCAPath) {
		t.Fatalf("ReadInClusterCA error = %v, want one naming %s", err, inClusterCAPath)
	}
}

func TestIsInClusterServiceName(t *testing.T) {
	for _, tc := range []struct {
		host string
		want bool
	}{
		{host: "kubernetes", want: true},
		{host: "kubernetes.default", want: true},
		{host: "kubernetes.default.svc", want: true},
		{host: "kubernetes.default.svc.cluster.local", want: true},
		{host: "Kubernetes.Default.SVC", want: true},
		{host: "kubernetes.default.svc.", want: true},
		{host: "kubernetes.example.com"},
		{host: "my-aks.hcp.eastus.azmk8s.io"},
		{host: ""},
	} {
		if got := isInClusterServiceName(tc.host); got != tc.want {
			t.Errorf("isInClusterServiceName(%q) = %v, want %v", tc.host, got, tc.want)
		}
	}
}

func TestDiscoverURL(t *testing.T) {
	t.Run("cluster-info URL wins when present", func(t *testing.T) {
		client := fake.NewSimpleClientset(clusterInfoCM(map[string]string{"kubeconfig": validKubeconfig}))
		// A usable FQDN fallback exists too; cluster-info must take precedence.
		t.Setenv("KUBERNETES_SERVICE_HOST", "fallback.example.com")
		t.Setenv("KUBERNETES_SERVICE_PORT_HTTPS", "443")

		url, err := DiscoverURL(context.Background(), client)
		if err != nil {
			t.Fatalf("DiscoverURL: %v", err)
		}

		if url != "https://control-plane.example:6443" {
			t.Fatalf("url = %q, want cluster-info value", url)
		}
	})

	t.Run("falls back to FQDN when cluster-info absent", func(t *testing.T) {
		t.Setenv("KUBERNETES_SERVICE_HOST", "my-aks.hcp.eastus.azmk8s.io")
		t.Setenv("KUBERNETES_SERVICE_PORT_HTTPS", "443")

		url, err := DiscoverURL(context.Background(), fake.NewSimpleClientset())
		if err != nil {
			t.Fatalf("DiscoverURL: %v", err)
		}

		if url != "https://my-aks.hcp.eastus.azmk8s.io:443" {
			t.Fatalf("url = %q, want FQDN fallback", url)
		}
	})

	t.Run("succeeds without reading the in-cluster CA", func(t *testing.T) {
		// The URL path must never touch the CA: an unreadable CA mount must not
		// prevent endpoint resolution. Outside a pod the kubelet's CA mount
		// does not exist, so a CA read here would fail.
		t.Setenv("KUBERNETES_SERVICE_HOST", "my-aks.hcp.eastus.azmk8s.io")
		t.Setenv("KUBERNETES_SERVICE_PORT_HTTPS", "443")

		if _, err := DiscoverURL(context.Background(), fake.NewSimpleClientset()); err != nil {
			t.Fatalf("DiscoverURL: %v", err)
		}
	})

	t.Run("errors when cluster-info absent and host is a ClusterIP", func(t *testing.T) {
		t.Setenv("KUBERNETES_SERVICE_HOST", "10.0.0.1")
		t.Setenv("KUBERNETES_SERVICE_PORT_HTTPS", "443")

		if _, err := DiscoverURL(context.Background(), fake.NewSimpleClientset()); err == nil {
			t.Fatal("DiscoverURL: expected error, got nil")
		}
	})
}
