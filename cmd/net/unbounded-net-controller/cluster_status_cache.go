// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"maps"
	"reflect"
	"slices"
	"sync"
	"time"

	corev1 "k8s.io/api/core/v1"
	"k8s.io/klog/v2"

	unboundednetv1alpha1 "github.com/Azure/unbounded/api/net/v1alpha1"
	"github.com/Azure/unbounded/cmd/net/internal/controller"
	statuspkg "github.com/Azure/unbounded/cmd/net/internal/status"
	statusv1alpha1 "github.com/Azure/unbounded/cmd/net/internal/status/v1alpha1"
)

// ClusterStatusCache maintains pre-built overview metadata and observed facts.
// Diagnostic arrays remain exclusively in the separate TTL detail lifecycle.
type ClusterStatusCache struct {
	mu     sync.RWMutex
	status *ClusterStatusResponse
	seq    uint64
	health *healthState

	// nodeIndex maps node name to index in status.Nodes for fast patching.
	nodeIndex map[string]int
	// nodeEventSeq rejects cache notifications that arrive out of mutation order.
	nodeEventSeq map[string]uint64

	// fullRebuildCh signals that infrastructure changed (sites/pools/peerings)
	// and a full rebuild is needed. Buffered 1 for coalescing.
	fullRebuildCh chan struct{}
	// nodeUpdateCh signals that a node's status changed and only that node
	// needs to be patched in the pre-built response. Buffered for coalescing.
	nodeUpdateCh chan struct{}
}

// NewClusterStatusCache creates a new ClusterStatusCache.
func NewClusterStatusCache(health *healthState) *ClusterStatusCache {
	return &ClusterStatusCache{
		health:        health,
		nodeIndex:     make(map[string]int),
		nodeEventSeq:  make(map[string]uint64),
		fullRebuildCh: make(chan struct{}, 1),
		nodeUpdateCh:  make(chan struct{}, 1),
	}
}

func nodeUpdateAffectsClusterStatus(oldNode, newNode *corev1.Node, now time.Time) bool {
	if oldNode == nil || newNode == nil ||
		!reflect.DeepEqual(oldNode.Labels, newNode.Labels) ||
		!reflect.DeepEqual(oldNode.Spec, newNode.Spec) ||
		!reflect.DeepEqual(oldNode.Status, newNode.Status) ||
		!nodeAnnotationsEqualExceptDiscoveredPublicIPExpiry(oldNode.Annotations, newNode.Annotations) {
		return true
	}

	oldExternalIPs, _, oldErr := controller.ResolveNodeExternalIPsAt(oldNode, now)
	newExternalIPs, _, newErr := controller.ResolveNodeExternalIPsAt(newNode, now)

	return (oldErr == nil) != (newErr == nil) || !slices.Equal(oldExternalIPs, newExternalIPs)
}

func nodeAnnotationsEqualExceptDiscoveredPublicIPExpiry(oldAnnotations, newAnnotations map[string]string) bool {
	for key, oldValue := range oldAnnotations {
		if key == unboundednetv1alpha1.NodeDiscoveredPublicIPExpiresAtAnnotation {
			continue
		}

		if newValue, ok := newAnnotations[key]; !ok || oldValue != newValue {
			return false
		}
	}

	for key := range newAnnotations {
		if key == unboundednetv1alpha1.NodeDiscoveredPublicIPExpiresAtAnnotation {
			continue
		}

		if _, ok := oldAnnotations[key]; !ok {
			return false
		}
	}

	return true
}

// Rebuild rebuilds the full status from scratch. Called on startup and
// periodically as a safety net.
func (c *ClusterStatusCache) Rebuild(ctx context.Context) {
	start := time.Now()
	status := fetchClusterStatus(ctx, c.health, c.health.pullEnabled.Load())

	idx := make(map[string]int, len(status.Nodes))
	for i := range status.Nodes {
		idx[status.Nodes[i].NodeInfo.Name] = i
	}

	c.mu.Lock()
	c.seq++
	status.Seq = c.seq
	c.status = status
	c.nodeIndex = idx
	c.mu.Unlock()

	duration := time.Since(start)
	if duration > 5*time.Second {
		klog.V(2).Infof("ClusterStatusCache: rebuild took %v (seq=%d, nodes=%d)", duration, status.Seq, status.NodeCount)
	} else {
		klog.V(4).Infof("ClusterStatusCache: rebuilt in %v (seq=%d, nodes=%d)", duration, status.Seq, status.NodeCount)
	}
}

// PatchNode updates a single node's cached status in-place without a full
// rebuild.
func (c *ClusterStatusCache) PatchNode(nodeName string, nodeStatus NodeStatusResponse) {
	c.patchNode(nodeName, nodeStatus, nil, 0)
}

// PatchOverview updates metadata and observed facts without collecting details.
func (c *ClusterStatusCache) PatchOverview(nodeName string, overview statusv1alpha1.NodeStatusOverview) {
	c.patchNode(nodeName, statuspkg.OverviewMetadata(overview), &overview, 0)
}

func (c *ClusterStatusCache) patchNodeEvent(nodeName string, nodeStatus NodeStatusResponse, eventSeq uint64) {
	c.patchNode(nodeName, nodeStatus, nil, eventSeq)
}

func (c *ClusterStatusCache) patchOverviewEvent(
	nodeName string,
	overview statusv1alpha1.NodeStatusOverview,
	eventSeq uint64,
) {
	c.patchNode(nodeName, statuspkg.OverviewMetadata(overview), &overview, eventSeq)
}

func (c *ClusterStatusCache) patchNode(
	nodeName string,
	nodeStatus NodeStatusResponse,
	overview *statusv1alpha1.NodeStatusOverview,
	eventSeq uint64,
) {
	now := time.Now()
	if overview == nil {
		projected := statuspkg.OverviewFromStatus(&nodeStatus, now)
		overview = &projected
	}

	nodeStatus = statuspkg.OverviewMetadata(*overview)
	nodeStatus.NodeInfo.ExternalIPs = c.resolveNodeExternalIPs(nodeName, now)

	c.mu.Lock()
	defer c.mu.Unlock()

	if c.status == nil {
		return
	}

	if eventSeq != 0 {
		if eventSeq <= c.nodeEventSeq[nodeName] {
			return
		}

		c.nodeEventSeq[nodeName] = eventSeq
	}

	if c.status.NodeOverviews == nil {
		c.status.NodeOverviews = make(map[string]*statusv1alpha1.NodeStatusOverview)
	}

	c.status.NodeOverviews[nodeName] = overview
	if i, ok := c.nodeIndex[nodeName]; ok && i < len(c.status.Nodes) {
		// Preserve controller-enriched fields across node-agent status updates.
		existing := c.status.Nodes[i]

		if nodeStatus.StatusSource == "" {
			nodeStatus.StatusSource = existing.StatusSource
		}

		if nodeStatus.NodeInfo.K8sReady == "" {
			nodeStatus.NodeInfo.K8sReady = existing.NodeInfo.K8sReady
		}

		if !nodeStatus.NodeInfo.IsGateway && existing.NodeInfo.IsGateway {
			nodeStatus.NodeInfo.IsGateway = true
		}

		if nodeStatus.NodeInfo.ProviderID == "" {
			nodeStatus.NodeInfo.ProviderID = existing.NodeInfo.ProviderID
		}

		if nodeStatus.NodeInfo.OSImage == "" {
			nodeStatus.NodeInfo.OSImage = existing.NodeInfo.OSImage
		}

		if nodeStatus.NodeInfo.Kernel == "" {
			nodeStatus.NodeInfo.Kernel = existing.NodeInfo.Kernel
		}

		if nodeStatus.NodeInfo.Kubelet == "" {
			nodeStatus.NodeInfo.Kubelet = existing.NodeInfo.Kubelet
		}

		if nodeStatus.NodeInfo.Arch == "" {
			nodeStatus.NodeInfo.Arch = existing.NodeInfo.Arch
		}

		if nodeStatus.NodeInfo.NodeOS == "" {
			nodeStatus.NodeInfo.NodeOS = existing.NodeInfo.NodeOS
		}

		if len(nodeStatus.NodeInfo.K8sLabels) == 0 && len(existing.NodeInfo.K8sLabels) > 0 {
			nodeStatus.NodeInfo.K8sLabels = existing.NodeInfo.K8sLabels
		}

		if nodeStatus.NodeInfo.K8sUpdatedAt == nil && existing.NodeInfo.K8sUpdatedAt != nil {
			nodeStatus.NodeInfo.K8sUpdatedAt = existing.NodeInfo.K8sUpdatedAt
		}

		if nodeStatus.NodePodInfo == nil && existing.NodePodInfo != nil {
			nodeStatus.NodePodInfo = existing.NodePodInfo
		}

		c.status.Nodes[i] = &nodeStatus
	} else {
		c.nodeIndex[nodeName] = len(c.status.Nodes)
		c.status.Nodes = append(c.status.Nodes, &nodeStatus)
		c.status.NodeCount = len(c.status.Nodes)
	}

	c.seq++
	c.status.Seq = c.seq
	c.status.Timestamp = now
}

func (c *ClusterStatusCache) resolveNodeExternalIPs(nodeName string, now time.Time) []string {
	if c.health == nil || c.health.nodeLister == nil {
		return nil
	}

	node, err := c.health.nodeLister.Get(nodeName)
	if err != nil {
		return nil
	}

	externalIPs, _, err := controller.ResolveNodeExternalIPsAt(node, now)
	if err != nil {
		return nil
	}

	return externalIPs
}

// MarkDirty signals that a node status changed. The cached response is
// patched in-place by PatchNode; this just notifies the broadcaster.
func (c *ClusterStatusCache) MarkDirty() {
	select {
	case c.nodeUpdateCh <- struct{}{}:
	default:
	}
}

// MarkFullRebuildNeeded signals that infrastructure changed (sites, pools,
// peerings) and a full rebuild is needed.
func (c *ClusterStatusCache) MarkFullRebuildNeeded() {
	select {
	case c.fullRebuildCh <- struct{}{}:
	default:
	}
}

// Get snapshots mutable containers; nested node data remains immutable and shared.
// Returns nil if the status has not been built yet.
func (c *ClusterStatusCache) Get() *ClusterStatusResponse {
	c.mu.RLock()
	defer c.mu.RUnlock()

	if c.status == nil {
		return nil
	}

	snapshot := *c.status
	snapshot.Nodes = slices.Clone(c.status.Nodes)
	snapshot.NodeOverviews = maps.Clone(c.status.NodeOverviews)

	return &snapshot
}

// GetSeq returns the current sequence number.
func (c *ClusterStatusCache) GetSeq() uint64 {
	c.mu.RLock()
	defer c.mu.RUnlock()

	return c.seq
}

// Run is the main loop that rebuilds the status when dirty.
// It coalesces: after receiving a dirty signal it waits up to 2s for more
// changes before rebuilding. A 60s ticker acts as a safety-net rebuild.
func (c *ClusterStatusCache) Run(ctx context.Context) {
	// Perform the initial build immediately.
	c.Rebuild(ctx)

	const coalesceDelay = 2 * time.Second

	safetyTicker := time.NewTicker(60 * time.Second)
	defer safetyTicker.Stop()

	for {
		select {
		case <-ctx.Done():
			return
		case <-c.fullRebuildCh:
			// Infrastructure changed -- coalesce briefly then full rebuild.
			coalesceTimer := time.NewTimer(coalesceDelay)

		drain:
			for {
				select {
				case <-ctx.Done():
					coalesceTimer.Stop()
					return
				case <-c.fullRebuildCh:
				case <-c.nodeUpdateCh:
					// Consume node updates too; they'll be covered by the rebuild.
				case <-coalesceTimer.C:
					break drain
				}
			}

			c.Rebuild(ctx)
		case <-c.nodeUpdateCh:
			// Node status changed -- no rebuild needed. PatchNode already
			// updated the cached response in-place. Drain queued updates.
			draining := true
			for draining {
				select {
				case <-c.nodeUpdateCh:
				default:
					draining = false
				}
			}
		case <-safetyTicker.C:
			// Periodic safety-net rebuild (e.g., to pick up new K8s node objects).
			c.Rebuild(ctx)
		}
	}
}
