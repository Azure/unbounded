// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package clusterinfo discovers the external Kubernetes API server endpoint and
// trust anchor without requiring them to be configured explicitly. The operator
// and metalman both advertise the endpoint to nodes that are still joining the
// cluster, so they share how it is discovered.
//
// The primary source is the standard cluster-info ConfigMap in the kube-public
// namespace, which kubeadm-provisioned clusters (including kind) publish. Some
// managed control planes (notably AKS) do not publish it; for those, DiscoverURL
// falls back to the KUBERNETES_SERVICE_HOST/PORT the kubelet injects, but only
// when it resolves to an external FQDN rather than the in-cluster ClusterIP (on
// AKS the kubernetes.azure.com/set-kube-service-host-fqdn pod annotation makes it the
// public API FQDN). The CA for that fallback comes from the in-cluster
// service-account mount (see ReadInClusterCA).
package clusterinfo

import (
	"context"
	"fmt"
	"net"
	"os"
	"strings"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/client-go/kubernetes"
	"k8s.io/client-go/tools/clientcmd"
)

// inClusterCAPath is the projected service-account CA bundle the kubelet mounts
// into every pod.
const inClusterCAPath = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt"

// Resolve reads the standard cluster-info ConfigMap from the kube-public
// namespace and returns the API server URL (e.g. "https://10.0.0.1:6443") and
// the PEM-encoded CA certificate from its embedded kubeconfig. Clusters
// provisioned by kubeadm (including kind) publish this ConfigMap; DiscoverURL
// adds a fallback for those that do not.
func Resolve(ctx context.Context, clientset kubernetes.Interface) (apiserverURL string, caPEM []byte, err error) {
	cm, err := clientset.CoreV1().ConfigMaps(metav1.NamespacePublic).Get(ctx, "cluster-info", metav1.GetOptions{})
	if err != nil {
		return "", nil, fmt.Errorf("get cluster-info ConfigMap from kube-public: %w", err)
	}

	kubeconfig, ok := cm.Data["kubeconfig"]
	if !ok {
		return "", nil, fmt.Errorf("kubeconfig key not found in cluster-info ConfigMap")
	}

	cfg, err := clientcmd.RESTConfigFromKubeConfig([]byte(kubeconfig))
	if err != nil {
		return "", nil, fmt.Errorf("parsing kubeconfig from cluster-info ConfigMap: %w", err)
	}

	if cfg.Host == "" {
		return "", nil, fmt.Errorf("cluster-info kubeconfig has no server URL")
	}

	if len(cfg.CAData) == 0 {
		return "", nil, fmt.Errorf("cluster-info kubeconfig has no CA certificate")
	}

	return cfg.Host, cfg.CAData, nil
}

// DiscoverURL resolves only the external API server URL, preferring the
// kube-public/cluster-info ConfigMap and falling back to the
// KUBERNETES_SERVICE_HOST FQDN (see kubeServiceHostEndpoint).
//
// Unlike a CA-inclusive resolve it never reads the in-cluster CA, so callers
// that advertise only the endpoint (e.g. the operator) do not fail when the CA
// mount is unavailable or unreadable.
func DiscoverURL(ctx context.Context, clientset kubernetes.Interface) (string, error) {
	apiserverURL, _, cmErr := Resolve(ctx, clientset)
	if cmErr == nil {
		return apiserverURL, nil
	}

	endpoint, ok := kubeServiceHostEndpoint()
	if !ok {
		return "", fmt.Errorf("cluster-info discovery failed (%w) and no external KUBERNETES_SERVICE_HOST FQDN is available", cmErr)
	}

	return endpoint, nil
}

// kubeServiceHostEndpoint builds the API server URL from the
// KUBERNETES_SERVICE_HOST and KUBERNETES_SERVICE_PORT_HTTPS/PORT environment
// variables the kubelet injects into pods.
//
// It returns ok=false unless the host is an external FQDN: an empty value, an IP
// literal (the in-cluster ClusterIP), or an in-cluster Service DNS name
// (kubernetes.default.svc, ...) is rejected, since none of those are reachable
// by a node that is still joining the cluster. On AKS the
// kubernetes.azure.com/set-kube-service-host-fqdn pod annotation makes this env the
// public API FQDN, which is accepted.
func kubeServiceHostEndpoint() (string, bool) {
	host := strings.TrimSpace(os.Getenv("KUBERNETES_SERVICE_HOST"))
	if host == "" {
		return "", false
	}

	if net.ParseIP(host) != nil {
		return "", false
	}

	if isInClusterServiceName(host) {
		return "", false
	}

	port := strings.TrimSpace(os.Getenv("KUBERNETES_SERVICE_PORT_HTTPS"))
	if port == "" {
		port = strings.TrimSpace(os.Getenv("KUBERNETES_SERVICE_PORT"))
	}

	if port == "" {
		port = "443"
	}

	return "https://" + net.JoinHostPort(host, port), true
}

// isInClusterServiceName reports whether host is an in-cluster DNS name for the
// API server Service. Those resolve only from inside the cluster, so they are
// never a valid endpoint to advertise to a node that is still joining.
func isInClusterServiceName(host string) bool {
	switch strings.ToLower(strings.TrimSuffix(host, ".")) {
	case "kubernetes", "kubernetes.default", "kubernetes.default.svc", "kubernetes.default.svc.cluster.local":
		return true
	default:
		return false
	}
}

// ReadInClusterCA reads the service-account CA bundle the kubelet mounts into
// every pod. It is the cluster CA and signs the API server serving certificate
// (including the AKS FQDN SAN), so it is the correct trust anchor for the
// KUBERNETES_SERVICE_HOST fallback when cluster-info is unavailable.
func ReadInClusterCA() ([]byte, error) {
	return readCA(inClusterCAPath)
}

func readCA(path string) ([]byte, error) {
	caPEM, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read in-cluster CA %q: %w", path, err)
	}

	if len(caPEM) == 0 {
		return nil, fmt.Errorf("in-cluster CA %q is empty", path)
	}

	return caPEM, nil
}
