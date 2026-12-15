// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package names holds the labels, taints, annotations, and paths centerpivot's
// parts agree on: the service, node-info, the operator component, and the host
// agent's part. It uses only the standard library, since the host agent links
// it.
package names

import "time"

// Prefix is the prefix of every label, taint, and annotation centerpivot uses,
// including trident-acl-agent's annotation contract.
const Prefix = "centerpivot.unbounded-cloud.io"

// Node labels, set through a MachineConfiguration's nodeLabels so they survive
// a rebuild, except paused, which an administrator sets.
const (
	// ManagedLabel marks a node centerpivot updates, when "true". On such a
	// node, Unbounded's host agent configures trident-acl-agent.
	ManagedLabel = Prefix + "/managed"
	// AppLabel names the Site app the node runs, when the Site has several.
	AppLabel = Prefix + "/app"
	// TrackLabel is the node's Nebraska track, instead of its app's default.
	TrackLabel = Prefix + "/track"
	// CanaryLabel puts a node first among those due, when "true".
	CanaryLabel = Prefix + "/canary"
	// PausedLabel starts no new update on a node, when "true".
	PausedLabel = Prefix + "/paused"
)

const (
	// UpdatingTaint keeps new pods off a node while it drains and restarts.
	// It is used instead of a cordon so a cordon someone else set is never
	// removed.
	UpdatingTaint = Prefix + "/updating"
	// AgentInfoAnnotation is the Node annotation with the node's Nebraska
	// identity.
	AgentInfoAnnotation = Prefix + "/agent-info"
	// StateAnnotation is the Machine annotation with the node's state. It is
	// on the Machine so it survives the Node being deleted to rebuild it.
	StateAnnotation = Prefix + "/state"
	// GrantFinalizer keeps a Machine whose state records a Nebraska grant
	// until the grant is ended, since the record goes with the Machine.
	GrantFinalizer = Prefix + "/grant"
	// KarpenterDoNotDisrupt keeps Karpenter from choosing to disrupt a node,
	// when "true". A drained node is empty, which consolidation looks for, so
	// the service sets it while a node updates.
	KarpenterDoNotDisrupt = "karpenter.sh/do-not-disrupt"
	// DoNotDisruptAnnotation marks a KarpenterDoNotDisrupt the service set,
	// so it removes only its own.
	DoNotDisruptAnnotation = Prefix + "/do-not-disrupt"
	// ClusterAutoscalerScaleDownDisabled keeps the Kubernetes Cluster
	// Autoscaler from scaling a node down, when "true". The service sets it
	// with KarpenterDoNotDisrupt, for the same reason.
	ClusterAutoscalerScaleDownDisabled = "cluster-autoscaler.kubernetes.io/scale-down-disabled"
	// ScaleDownDisabledAnnotation marks a ClusterAutoscalerScaleDownDisabled
	// the service set, so it removes only its own.
	ScaleDownDisabledAnnotation = Prefix + "/scale-down-disabled"
)

// VersionKey is the os-release key that holds an ACL image's version, such as
// IMAGE_VERSION="3.20261128.1": the build's date and its number that day, so
// two builds of a day differ, where VERSION_ID may not. trident-acl-agent
// reports it to Nebraska, and node-info publishes it, so the two must read the
// same key. Images that don't set it have no version, and their nodes aren't
// updated.
const VersionKey = "IMAGE_VERSION"

// The timeouts the host agent sets for trident-acl-agent's Trident calls, its
// own defaults, so the service's deadlines build on the agent's real ones.
const (
	// AgentStageTimeout bounds the agent's stage, which downloads the image.
	AgentStageTimeout = 20 * time.Minute
	// AgentFinalizeTimeout bounds the agent's finalize, and its commit after
	// the restart.
	AgentFinalizeTimeout = 10 * time.Minute
)

// HostOSReleasePath is where systemd-nspawn binds the host's os-release in
// every machine, so a pod on an ACL node can read the host's version.
const HostOSReleasePath = "/run/host/os-release"
