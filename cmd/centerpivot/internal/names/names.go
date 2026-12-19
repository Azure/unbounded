// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package names holds the labels, taints, annotations, and paths centerpivot's
// parts agree on: the service, node-info, the operator component, and the host
// agent's part. It uses only the standard library, since the host agent links
// it.
package names

// Prefix identifies centerpivot's metadata and is the default for the
// separate trident-acl-agent annotation contract.
const Prefix = "centerpivot.unbounded-cloud.io"

// PolicyLabel enrolls a Machine in a named ConfigMap rollout policy.
const PolicyLabel = Prefix + "/policy"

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

// HostOSReleasePath is where systemd-nspawn binds the host's os-release in
// every machine, so a pod on an ACL node can read the host's version.
const HostOSReleasePath = "/run/host/os-release"
