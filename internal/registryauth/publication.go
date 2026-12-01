// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package registryauth

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"hash/fnv"
	"time"

	"k8s.io/apimachinery/pkg/labels"
	"k8s.io/apimachinery/pkg/selection"

	"github.com/Azure/unbounded/internal/systemns"
)

// The operator publishes the node policy in one ConfigMap that every node agent
// watches, and each agent reports its result in labels on its own Node. A policy
// change therefore costs one write and one watch event per node, reporting costs
// at most one Node patch per node, and the operator and CLI read convergence
// from labels instead of reading every node.
const (
	// PolicyConfigMapName is the ConfigMap, in PolicyNamespace, that publishes
	// the node policy.
	PolicyConfigMapName = "gantry-node-auth"
	// PolicyKey is the PolicyConfigMapName key holding the Publication.
	PolicyKey = "policy.json"
	// PolicyNamespace is the namespace node agents read the policy from. They
	// have no setting for the operator's namespace, so the operator publishes a
	// managed policy only when it runs here.
	PolicyNamespace = systemns.Default

	// PolicyLabel is the Node label naming, by PolicyID, the policy the node's
	// StateLabel refers to.
	PolicyLabel = "registry-auth.unbounded-cloud.io/policy"
	// StateLabel is the Node label holding the node's State for that policy.
	StateLabel = "registry-auth.unbounded-cloud.io/state"
	// MessageAnnotation is the Node annotation explaining a Pending or Failed
	// state.
	MessageAnnotation = "registry-auth.unbounded-cloud.io/message"

	// ExternalPolicyID is the PolicyID of the external policy.
	ExternalPolicyID = "external"
)

// State is a node's registry-auth state for the policy in its PolicyLabel. A
// node without the labels runs the external policy with nothing to undo.
type State string

const (
	// StateConfigured reports the managed provider is applied and the running
	// kubelet verified.
	StateConfigured State = "Configured"
	// StatePending reports the node is retrying; MessageAnnotation says why.
	StatePending State = "Pending"
	// StateFailed reports the node spent its kubelet restart budget for the
	// policy and does not retry it until the policy changes.
	StateFailed State = "Failed"
)

const (
	// restartSpacing is the average time between the fleet's kubelet restarts
	// for a new policy: about 17 restarts per second.
	restartSpacing = 60 * time.Millisecond
	// MaxRestartWindow bounds how long a new policy takes to restart every
	// node's kubelet. 10,000 nodes reach it.
	MaxRestartWindow = 10 * time.Minute
)

// PolicyID names the policy in Node labels: ExternalPolicyID for any policy
// that is not managed, otherwise the first 16 hex digits of its SHA-256.
func (c Config) PolicyID() string {
	if c.Mode != IdentityBindingMode {
		return ExternalPolicyID
	}

	data, err := json.Marshal(c)
	if err != nil {
		return ""
	}

	sum := sha256.Sum256(data)

	return hex.EncodeToString(sum[:8])
}

// Publication is the PolicyKey document: the node policy and how quickly the
// fleet may restart kubelets to apply it.
type Publication struct {
	Policy Config `json:"policy"`
	// PublishedAt is when the operator published Policy.
	PublishedAt time.Time `json:"publishedAt"`
	// RestartWindowSeconds spreads the nodes' first kubelet restart for Policy
	// over this many seconds after PublishedAt.
	RestartWindowSeconds int64 `json:"restartWindowSeconds,omitempty"`
}

// ParsePublication decodes and validates a PolicyKey document.
func ParsePublication(data string) (Publication, error) {
	var p Publication
	if err := json.Unmarshal([]byte(data), &p); err != nil {
		return Publication{}, fmt.Errorf("parse %s: %w", PolicyKey, err)
	}

	if err := p.Policy.Validate(); err != nil {
		return Publication{}, fmt.Errorf("invalid %s: %w", PolicyKey, err)
	}

	return p, nil
}

// RestartWindow is the window over which nodes restart their kubelets for a new
// policy: restartSpacing per node, at most MaxRestartWindow. Small clusters
// restart at once.
func RestartWindow(nodes int) time.Duration {
	return min(time.Duration(nodes)*restartSpacing, MaxRestartWindow)
}

// RestartAt is when nodeName may first restart its kubelet for the published
// policy. The offset into the restart window is stable for the node and policy,
// so the fleet's restarts spread evenly over the window and a restarted agent
// keeps its place. A node joining after the window restarts at once.
func (p Publication) RestartAt(nodeName string) time.Time {
	window := time.Duration(p.RestartWindowSeconds) * time.Second
	if window <= 0 {
		return p.PublishedAt
	}

	h := fnv.New64a()
	_, _ = h.Write([]byte(p.Policy.PolicyID() + "/" + nodeName))

	return p.PublishedAt.Add(time.Duration(h.Sum64() % uint64(window)))
}

// Outcome is where a node stands against a policy.
type Outcome int

const (
	// Converging nodes have not applied the policy yet, or are retrying it.
	Converging Outcome = iota
	// Converged nodes run the policy.
	Converged
	// Failed nodes spent their kubelet restart budget for the policy.
	Failed
)

// NodeOutcome classifies a node by its labels against the policy with this
// PolicyID. Under the external policy a node without labels has nothing to
// undo, so it has converged. Under a managed policy it has not reported, which
// also covers a node whose agent cannot apply the policy.
func NodeOutcome(nodeLabels map[string]string, policyID string) Outcome {
	reported, ok := nodeLabels[PolicyLabel]

	switch {
	case !ok && policyID == ExternalPolicyID:
		return Converged
	case !ok || reported != policyID:
		return Converging
	}

	switch State(nodeLabels[StateLabel]) {
	case StateFailed:
		return Failed
	case StateConfigured:
		if policyID != ExternalPolicyID {
			return Converged
		}
	}

	return Converging
}

// ConvergingDetail explains why the node with this name, labels and annotations
// has not converged on the policy with this PolicyID.
func ConvergingDetail(name string, nodeLabels, nodeAnnotations map[string]string, policyID string) string {
	reported, ok := nodeLabels[PolicyLabel]

	switch {
	case !ok:
		return name + " has not reported; managed registry auth needs a node agent with Unbounded registry-auth support, such as an AKS Flex Node agent that includes it"
	case reported != policyID:
		return name + " still reports registry-auth policy " + reported
	}

	if message := nodeAnnotations[MessageAnnotation]; message != "" {
		return name + ": " + message
	}

	return name + " is applying the policy"
}

// ConvergingSelectors returns label selectors that, between them, select the
// nodes NodeOutcome reports as Converging for policyID, restricted to nodes
// matching base. Each is a server-side query, so a caller asks whether any node
// still converges without reading every node.
func ConvergingSelectors(base map[string]string, policyID string) []labels.Selector {
	if policyID == ExternalPolicyID {
		return []labels.Selector{
			selector(base, requirement(PolicyLabel, selection.Exists), requirement(PolicyLabel, selection.NotEquals, policyID)),
			selector(base, requirement(PolicyLabel, selection.Equals, policyID), requirement(StateLabel, selection.NotEquals, string(StateFailed))),
		}
	}

	return []labels.Selector{
		selector(base, requirement(PolicyLabel, selection.NotEquals, policyID)),
		selector(base, requirement(PolicyLabel, selection.Equals, policyID),
			requirement(StateLabel, selection.NotIn, string(StateConfigured), string(StateFailed))),
	}
}

// FailedSelector selects the nodes NodeOutcome reports as Failed for policyID,
// restricted to nodes matching base.
func FailedSelector(base map[string]string, policyID string) labels.Selector {
	return selector(base, requirement(PolicyLabel, selection.Equals, policyID), requirement(StateLabel, selection.Equals, string(StateFailed)))
}

func selector(base map[string]string, extra ...labels.Requirement) labels.Selector {
	return labels.SelectorFromSet(base).Add(extra...)
}

func requirement(key string, op selection.Operator, values ...string) labels.Requirement {
	req, err := labels.NewRequirement(key, op, values)
	if err != nil {
		panic(fmt.Sprintf("registryauth: invalid label requirement %s %s %v: %v", key, op, values, err))
	}

	return *req
}
