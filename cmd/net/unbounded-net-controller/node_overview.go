// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"fmt"
	"time"

	statuspkg "github.com/Azure/unbounded/cmd/net/internal/status"
	statusv1alpha1 "github.com/Azure/unbounded/cmd/net/internal/status/v1alpha1"
)

// fetchNodeOverview never falls back to the legacy detailed endpoint. Explicit
// observed fields are required so a full-shaped response cannot look healthy
// merely because it omitted summary counts.
func fetchNodeOverview(ctx context.Context, nodeName, nodeIP string, port int, auth nodeStatusAuth) (*statusv1alpha1.NodeStatusOverview, error) {
	var response struct {
		statusv1alpha1.NodeStatusOverview
		PeerCount     *int  `json:"peerCount"`
		HealthyPeers  *int  `json:"healthyPeers"`
		RouteCount    *int  `json:"routeCount"`
		RouteMismatch *bool `json:"routeMismatch"`
	}
	if err := fetchNodeJSON(ctx, nodeIP, port, "/status/summary", &response, auth); err != nil {
		return nil, err
	}

	if response.NodeInfo.Name != nodeName || response.PeerCount == nil ||
		response.HealthyPeers == nil || response.RouteCount == nil || response.RouteMismatch == nil {
		return nil, fmt.Errorf("node %q returned missing or mismatched summary facts", nodeName)
	}

	overview := response.NodeStatusOverview
	overview.PeerCount = *response.PeerCount
	overview.HealthyPeers = *response.HealthyPeers
	overview.RouteCount = *response.RouteCount

	overview.RouteMismatch = *response.RouteMismatch
	if err := validateOverviewCounts(overview); err != nil {
		return nil, fmt.Errorf("node %q returned invalid summary counts: %w", nodeName, err)
	}

	return &overview, nil
}

func validateOverviewCounts(overview statusv1alpha1.NodeStatusOverview) error {
	if overview.PeerCount < 0 || overview.HealthyPeers < 0 ||
		overview.HealthyPeers > overview.PeerCount || overview.RouteCount < 0 ||
		overview.RouteMismatchCount < 0 || overview.UnhealthyPeerLinks < 0 ||
		overview.UnhealthyPeerLinks > overview.PeerCount ||
		(overview.RouteMismatchCount > 0 && !overview.RouteMismatch) {
		return fmt.Errorf("summary contains invalid observed counts")
	}

	return nil
}

// StoreOverview replaces routine wire state without retaining diagnostic arrays.
func (c *NodeStatusCache) StoreOverview(nodeName string, overview statusv1alpha1.NodeStatusOverview, source string) (uint64, error) {
	if nodeName == "" || (overview.NodeInfo.Name != "" && overview.NodeInfo.Name != nodeName) {
		return 0, fmt.Errorf("summary identity does not match node %q", nodeName)
	}

	if err := validateOverviewCounts(overview); err != nil {
		return 0, err
	}

	overview.NodeInfo.Name = nodeName

	if source == "" {
		source = "push"
	}

	overview.StatusSource = source
	metadata := statuspkg.OverviewMetadata(overview)

	c.mu.Lock()

	revision := uint64(1)
	if previous := c.entries[nodeName]; previous != nil {
		revision = previous.Revision + 1
	}

	entry := &CachedNodeStatus{
		Status: &metadata, Overview: &overview, Source: source,
		Revision: revision, ReceivedAt: time.Now(),
	}
	c.entries[nodeName] = entry
	c.eventSeq++
	eventSeq := c.eventSeq
	fn := c.onOverviewChange
	c.mu.Unlock()

	if fn != nil {
		fn(nodeName, entry.overviewForNotification(), eventSeq)
	}

	return revision, nil
}

// Notifications use controller receipt time, matching full cluster rebuilds,
// without changing the node's wire metadata or renewing it on source changes.
func (entry *CachedNodeStatus) overviewForNotification() statusv1alpha1.NodeStatusOverview {
	overview := *entry.Overview
	received := entry.ReceivedAt
	overview.LastPushTime = &received

	return overview
}

// SetOnOverviewChange registers the summary-only cache mutation callback.
func (c *NodeStatusCache) SetOnOverviewChange(fn func(string, statusv1alpha1.NodeStatusOverview, uint64)) {
	c.mu.Lock()
	defer c.mu.Unlock()

	c.onOverviewChange = fn
}
