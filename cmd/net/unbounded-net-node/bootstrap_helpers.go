// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"golang.org/x/crypto/curve25519"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/fields"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/apimachinery/pkg/watch"
	"k8s.io/client-go/kubernetes"
	"k8s.io/klog/v2"

	"github.com/Azure/unbounded/cmd/net/internal/ipam"
	"github.com/Azure/unbounded/internal/version"
)

// higherPriorityCNIConfigFiles returns CNI configuration files that sort before
// the node agent's file and will therefore be selected as the active CNI config.
func higherPriorityCNIConfigFiles(dir, ownConfFile string) ([]string, error) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, nil
		}

		return nil, fmt.Errorf("failed to read CNI conf directory %s: %w", dir, err)
	}

	var names []string

	for _, entry := range entries {
		name := entry.Name()
		if entry.IsDir() || name == ownConfFile || name >= ownConfFile {
			continue
		}

		switch filepath.Ext(name) {
		case ".conf", ".conflist", ".json":
			names = append(names, name)
		}
	}

	return names, nil
}

func waitForPodCIDRsAndConfigure(ctx context.Context, clientset kubernetes.Interface, cfg *config, healthState *nodeHealthState) ([]string, error) {
	return waitForPodCIDRsAndConfigureValidated(ctx, clientset, cfg, healthState, nil)
}

func waitForAdoptedNodePodCIDRsAndConfigure(
	ctx context.Context,
	clientset kubernetes.Interface,
	cfg *config,
	healthState *nodeHealthState,
	adopted nodeAssignment,
) ([]string, error) {
	return waitForPodCIDRsAndConfigureValidated(ctx, clientset, cfg, healthState, func(node *corev1.Node) error {
		return validateAdoptedNodeAssignment(node, adopted)
	})
}

func waitForPodCIDRsAndConfigureValidated(
	ctx context.Context,
	clientset kubernetes.Interface,
	cfg *config,
	healthState *nodeHealthState,
	validateNode func(*corev1.Node) error,
) ([]string, error) {
	for {
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		default:
		}

		// Get the node to check if podCIDRs are already set
		node, err := clientset.CoreV1().Nodes().Get(ctx, cfg.NodeName, metav1.GetOptions{})
		if err != nil {
			klog.Errorf("Failed to get node %s: %v", cfg.NodeName, err)

			if err := waitForCNIRetry(ctx, cfg.cniRetryInterval); err != nil {
				return nil, err
			}

			continue
		}

		if validateNode != nil {
			if err := validateNode(node); err != nil {
				return nil, err
			}
		}

		// Check if podCIDRs are already assigned
		if len(node.Spec.PodCIDRs) > 0 {
			if _, err := ipam.ConfigFromCIDRs(node.Spec.PodCIDRs); err != nil {
				return nil, err
			}

			klog.V(4).Infof("Node %s has podCIDRs: %v", cfg.NodeName, node.Spec.PodCIDRs)

			if err := guardedWriteCNIConfig(ctx, cfg, node.Spec.PodCIDRs, healthState); err != nil {
				klog.V(4).Infof("CNI configuration retry: %v", err)

				if err := waitForCNIRetry(ctx, cfg.cniRetryInterval); err != nil {
					return nil, err
				}

				continue
			}

			klog.Info("CNI configuration written successfully")

			return node.Spec.PodCIDRs, nil
		}

		klog.Infof("Node %s has no podCIDRs yet, watching for assignment...", cfg.NodeName)

		// Watch for podCIDR assignment
		watcher, err := clientset.CoreV1().Nodes().Watch(ctx, metav1.ListOptions{
			FieldSelector:   fields.OneTermEqualSelector("metadata.name", cfg.NodeName).String(),
			ResourceVersion: node.ResourceVersion,
		})
		if err != nil {
			klog.Errorf("Failed to watch node: %v", err)

			if err := waitForCNIRetry(ctx, cfg.cniRetryInterval); err != nil {
				return nil, err
			}

			continue
		}

		// Process watch events until podCIDRs are set
		watchCh := watcher.ResultChan()

	watchLoop:
		for {
			select {
			case <-ctx.Done():
				watcher.Stop()
				return nil, ctx.Err()

			case event, ok := <-watchCh:
				if !ok {
					klog.Warning("Watch channel closed, restarting watch")
					break watchLoop
				}

				switch event.Type {
				case watch.Added, watch.Modified:
					updatedNode, ok := event.Object.(*corev1.Node)
					if !ok {
						klog.Warning("Received non-node object from watch")
						continue
					}

					if validateNode != nil {
						if err := validateNode(updatedNode); err != nil {
							watcher.Stop()

							return nil, err
						}
					}

					if len(updatedNode.Spec.PodCIDRs) > 0 {
						if _, err := ipam.ConfigFromCIDRs(updatedNode.Spec.PodCIDRs); err != nil {
							watcher.Stop()
							return nil, err
						}

						klog.Infof("Node %s podCIDRs assigned: %v", cfg.NodeName, updatedNode.Spec.PodCIDRs)
						watcher.Stop()

						if err := guardedWriteCNIConfig(ctx, cfg, updatedNode.Spec.PodCIDRs, healthState); err != nil {
							klog.V(4).Infof("CNI configuration retry: %v", err)

							if err := waitForCNIRetry(ctx, cfg.cniRetryInterval); err != nil {
								return nil, err
							}

							break watchLoop
						}

						klog.Info("CNI configuration written successfully")

						return updatedNode.Spec.PodCIDRs, nil
					}

				case watch.Deleted:
					klog.Warningf("Node %s was deleted", cfg.NodeName)
					watcher.Stop()

					return nil, fmt.Errorf("node %s was deleted", cfg.NodeName)

				case watch.Error:
					klog.Errorf("Watch error: %v", event.Object)
					break watchLoop
				}
			}
		}

		watcher.Stop()
	}
}

func waitForCNIRetry(ctx context.Context, delay time.Duration) error {
	if delay <= 0 {
		delay = 5 * time.Second
	}

	timer := time.NewTimer(delay)
	defer timer.Stop()

	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-timer.C:
		return nil
	}
}

func writeCNIConfigUnchecked(cfg *config, podCIDRs []string) error {
	start := time.Now()
	err := doWriteCNIConfig(cfg, podCIDRs)

	nodeCNIConfigWriteDuration.Observe(time.Since(start).Seconds())

	if err != nil {
		nodeCNIConfigWrites.WithLabelValues("error").Inc()
	} else {
		nodeCNIConfigWrites.WithLabelValues("success").Inc()
	}

	return err
}

func doWriteCNIConfig(cfg *config, podCIDRs []string) error {
	socketPath := cfg.IPAMSocketPath
	if socketPath == ipam.DefaultSocketPath {
		socketPath = ""
	}

	// Bridge MTU matches the configured WireGuard tunnel MTU (cfg.MTU is
	// always non-zero after config normalization).
	bridgeMTU := cfg.MTU

	// Build CNI conflist
	cniConfig := CNIConfig{
		CNIVersion: "0.4.0",
		Name:       "unbounded-net",
		Plugins: []PluginConf{
			{
				Type:         "bridge",
				Bridge:       cfg.BridgeName,
				IsGateway:    true,
				IsDefaultGW:  true,
				ForceAddress: true,
				IPMasq:       false,
				HairpinMode:  true,
				MTU:          bridgeMTU,
				IPAM: &IPAMConfig{
					Type:       "unbounded-ipam",
					SocketPath: socketPath,
				},
			},
			{
				Type: "portmap",
				Capabilities: &Caps{
					PortMappings: true,
				},
			},
			{
				Type: "loopback",
			},
		},
	}

	// Marshal to JSON with indentation
	data, err := json.MarshalIndent(cniConfig, "", "  ")
	if err != nil {
		return fmt.Errorf("failed to marshal CNI config: %w", err)
	}

	higherPriorityFiles, err := higherPriorityCNIConfigFiles(cfg.CNIConfDir, cfg.CNIConfFile)
	if err != nil {
		return err
	}

	if len(higherPriorityFiles) > 0 {
		klog.Warningf(
			"CNI configuration files %s have higher priority than %s due to lexicographic ordering; "+
				"unbounded-net CNI is not the active CNI plugin",
			strings.Join(higherPriorityFiles, ", "), cfg.CNIConfFile,
		)
	}

	// Ensure the CNI conf directory exists
	if err := os.MkdirAll(cfg.CNIConfDir, 0o755); err != nil {
		return fmt.Errorf("failed to create CNI conf directory: %w", err)
	}

	// Write to a temp file first, then rename for atomic write
	confPath := filepath.Join(cfg.CNIConfDir, cfg.CNIConfFile)

	tmpPath := confPath + ".tmp"

	defer func() {
		if err := cfg.removeFile(tmpPath); err != nil && !errors.Is(err, os.ErrNotExist) {
			klog.Warningf("Failed to remove temporary CNI configuration %s: %v", tmpPath, err)
		}
	}()

	if err := cfg.writeFile(tmpPath, data, 0o644); err != nil {
		return fmt.Errorf("failed to write temp CNI config: %w", err)
	}

	if err := cfg.renameFile(tmpPath, confPath); err != nil {
		return fmt.Errorf("failed to rename CNI config: %w", err)
	}

	klog.Infof("Wrote CNI config to %s", confPath)

	return nil
}

// allowedWireGuardPrefixes lists directory prefixes considered safe for WireGuard key storage.
var allowedWireGuardPrefixes = []string{"/var/", "/etc/", "/run/", "/host/"}

// validateWireGuardDir checks that dir is a safe absolute path without traversal components.
func validateWireGuardDir(dir string) error {
	if !filepath.IsAbs(dir) {
		return fmt.Errorf("wireguard directory must be an absolute path, got %q", dir)
	}

	cleaned := filepath.Clean(dir)
	for _, component := range strings.Split(cleaned, string(filepath.Separator)) {
		if component == ".." {
			return fmt.Errorf("wireguard directory must not contain path traversal components, got %q", dir)
		}
	}

	for _, prefix := range allowedWireGuardPrefixes {
		if strings.HasPrefix(cleaned+"/", prefix) {
			return nil
		}
	}

	return fmt.Errorf("wireguard directory %q is not under an allowed prefix (%s)", dir, strings.Join(allowedWireGuardPrefixes, ", "))
}

func ensureWireGuardKeys(cfg *config) (string, error) {
	if err := validateWireGuardDir(cfg.WireGuardDir); err != nil {
		return "", err
	}

	privKeyPath := filepath.Join(cfg.WireGuardDir, "server.priv")
	pubKeyPath := filepath.Join(cfg.WireGuardDir, "server.pub")

	// Attempt to open private key directly to avoid TOCTOU race
	privKeyFile, err := os.Open(privKeyPath)
	if err == nil {
		_ = privKeyFile.Close() //nolint:errcheck
		// Private key exists, read the public key
		pubKeyData, err := os.ReadFile(pubKeyPath)
		if err != nil {
			return "", fmt.Errorf("private key exists but failed to read public key: %w", err)
		}

		return string(pubKeyData), nil
	}

	if !errors.Is(err, os.ErrNotExist) {
		return "", fmt.Errorf("failed to open private key file: %w", err)
	}

	// Generate new keys
	klog.Info("Generating new WireGuard keys")

	// Generate private key (32 random bytes, then clamp for Curve25519)
	var privateKey [32]byte
	if _, err := rand.Read(privateKey[:]); err != nil {
		return "", fmt.Errorf("failed to generate random bytes: %w", err)
	}
	// Clamp the private key for Curve25519
	privateKey[0] &= 248
	privateKey[31] &= 127
	privateKey[31] |= 64

	// Verify the clamped key is not all zeros (defensive check)
	var zeroKey [32]byte
	if privateKey == zeroKey {
		return "", fmt.Errorf("generated WireGuard private key is all zeros after clamping")
	}

	// Derive public key
	var publicKey [32]byte
	curve25519.ScalarBaseMult(&publicKey, &privateKey)

	// Encode keys as base64
	privKeyB64 := base64.StdEncoding.EncodeToString(privateKey[:])
	pubKeyB64 := base64.StdEncoding.EncodeToString(publicKey[:])

	// Ensure wireguard directory exists
	if err := os.MkdirAll(cfg.WireGuardDir, 0o700); err != nil {
		return "", fmt.Errorf("failed to create wireguard directory: %w", err)
	}

	// Write private key (mode 0600 - owner read/write only)
	if err := os.WriteFile(privKeyPath, []byte(privKeyB64), 0o600); err != nil {
		return "", fmt.Errorf("failed to write private key: %w", err)
	}

	// Write public key (mode 0644 - readable by all)
	if err := os.WriteFile(pubKeyPath, []byte(pubKeyB64), 0o644); err != nil {
		return "", fmt.Errorf("failed to write public key: %w", err)
	}

	klog.Infof("WireGuard keys written to %s", cfg.WireGuardDir)

	return pubKeyB64, nil
}

// annotationPatch is used to build a safe JSON merge patch for node annotations.
type annotationPatch struct {
	Metadata struct {
		Annotations map[string]string `json:"annotations"`
	} `json:"metadata"`
}

// annotateNodeWithPubKey adds the WireGuard public key annotation to the node.
func annotateNodeWithPubKey(ctx context.Context, clientset kubernetes.Interface, nodeName, pubKey string) error {
	var p annotationPatch

	p.Metadata.Annotations = map[string]string{WireGuardPubKeyAnnotation: pubKey}

	patch, err := json.Marshal(p)
	if err != nil {
		return fmt.Errorf("failed to marshal annotation patch: %w", err)
	}

	_, err = clientset.CoreV1().Nodes().Patch(ctx, nodeName, types.MergePatchType, patch, metav1.PatchOptions{})
	if err != nil {
		return fmt.Errorf("failed to patch node: %w", err)
	}

	return nil
}

// annotateNodeWithMTU adds (or updates) the tunnel MTU annotation on the node.
func annotateNodeWithMTU(ctx context.Context, clientset kubernetes.Interface, nodeName string, mtu int) error {
	var p annotationPatch

	p.Metadata.Annotations = map[string]string{TunnelMTUAnnotation: fmt.Sprintf("%d", mtu)}

	patch, err := json.Marshal(p)
	if err != nil {
		return fmt.Errorf("failed to marshal MTU annotation patch: %w", err)
	}

	_, err = clientset.CoreV1().Nodes().Patch(ctx, nodeName, types.MergePatchType, patch, metav1.PatchOptions{})
	if err != nil {
		return fmt.Errorf("failed to patch node with MTU annotation: %w", err)
	}

	return nil
}

// taintGatewayNode adds a NoSchedule taint to gateway nodes to prevent regular workloads
// from being scheduled on them (since they don't have regular pod CIDR routing)
func taintGatewayNode(ctx context.Context, clientset kubernetes.Interface, nodeName string) error {
	// Get current node to check if taint already exists
	node, err := clientset.CoreV1().Nodes().Get(ctx, nodeName, metav1.GetOptions{})
	if err != nil {
		return fmt.Errorf("failed to get node: %w", err)
	}

	// Check if taint already exists
	for _, taint := range node.Spec.Taints {
		if taint.Key == GatewayNodeTaintKey {
			klog.V(2).Infof("Gateway taint already exists on node %s", nodeName)
			return nil
		}
	}

	// Add the gateway taint using a JSON patch to append to existing taints
	// JSON Patch RFC 6902: "add" operation with "-" appends to array
	var patch []byte
	if len(node.Spec.Taints) == 0 {
		// No existing taints - create the taints array with our taint
		patch = []byte(fmt.Sprintf(`[{"op":"add","path":"/spec/taints","value":[{"key":"%s","value":"true","effect":"NoSchedule"}]}]`,
			GatewayNodeTaintKey))
	} else {
		// Existing taints - append to the array
		patch = []byte(fmt.Sprintf(`[{"op":"add","path":"/spec/taints/-","value":{"key":"%s","value":"true","effect":"NoSchedule"}}]`,
			GatewayNodeTaintKey))
	}

	_, err = clientset.CoreV1().Nodes().Patch(ctx, nodeName, types.JSONPatchType, patch, metav1.PatchOptions{})
	if err != nil {
		return fmt.Errorf("failed to taint node: %w", err)
	}

	klog.Infof("Added gateway taint to node %s: %s=true:NoSchedule", nodeName, GatewayNodeTaintKey)

	return nil
}

var (
	gatewayTaintRemovalMaxAttempts  = 5
	gatewayTaintRemovalInitialDelay = 100 * time.Millisecond
	gatewayTaintRemovalMaxDelay     = time.Second
)

// isRetryableGatewayTaintPatchError reports whether a taint removal patch lost
// a race with another writer. A failed JSON patch test operation is returned as
// a 422 without object details, whereas admission denials also use 422 by
// default but name the rejected object and are not retried.
func isRetryableGatewayTaintPatchError(err error) bool {
	if apierrors.IsConflict(err) {
		return true
	}

	if !apierrors.IsInvalid(err) {
		return false
	}

	var status apierrors.APIStatus
	if !errors.As(err, &status) {
		return false
	}

	details := status.Status().Details

	return details == nil || (details.Kind == "" && details.Name == "")
}

func removeGatewayNodeTaint(ctx context.Context, clientset kubernetes.Interface, nodeName string) error {
	delay := gatewayTaintRemovalInitialDelay

	for attempt := 1; ; attempt++ {
		node, err := clientset.CoreV1().Nodes().Get(ctx, nodeName, metav1.GetOptions{})
		if err != nil {
			return fmt.Errorf("get node before removing gateway taint: %w", err)
		}

		index := -1

		for i := range node.Spec.Taints {
			if taint := node.Spec.Taints[i]; taint.Key == GatewayNodeTaintKey && taint.Value == "true" && taint.Effect == corev1.TaintEffectNoSchedule {
				index = i

				break
			}
		}

		if index < 0 {
			return nil
		}

		patch, err := json.Marshal([]map[string]interface{}{
			{
				"op":    "test",
				"path":  fmt.Sprintf("/spec/taints/%d", index),
				"value": node.Spec.Taints[index],
			},
			{
				"op":   "remove",
				"path": fmt.Sprintf("/spec/taints/%d", index),
			},
		})
		if err != nil {
			return fmt.Errorf("marshal gateway taint removal patch: %w", err)
		}

		if _, err := clientset.CoreV1().Nodes().Patch(ctx, nodeName, types.JSONPatchType, patch, metav1.PatchOptions{}); err != nil {
			if !isRetryableGatewayTaintPatchError(err) {
				return fmt.Errorf("remove gateway taint: %w", err)
			}

			if attempt >= gatewayTaintRemovalMaxAttempts {
				return fmt.Errorf("remove gateway taint after %d attempts: %w", attempt, err)
			}

			timer := time.NewTimer(delay)
			select {
			case <-ctx.Done():
				timer.Stop()

				return fmt.Errorf("remove gateway taint: %w", errors.Join(err, context.Cause(ctx)))
			case <-timer.C:
			}

			delay = min(delay*2, gatewayTaintRemovalMaxDelay)

			continue
		}

		klog.Infof("Removed gateway taint from node %s", nodeName)

		return nil
	}
}

func nodeAgentBuildInfo() *BuildInfo {
	return &BuildInfo{
		Version:   version.Version,
		Commit:    version.GitCommit,
		BuildTime: version.BuildTime,
	}
}
