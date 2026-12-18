// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"crypto/sha256"
	"fmt"
	"maps"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/log"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
)

const defaultRequestKey = names.Prefix + "/update-request"

// A Machine patch can succeed before the Node patch fails. Remember what we
// actually observed on the original Node, even across a new stage ID. A copied
// ID on a changed payload or a replacement Node is not proof of ownership.
func requestFingerprint(node *corev1.Node, key string) string {
	return fmt.Sprintf("%x", sha256.Sum256([]byte(string(node.UID)+"\x00"+key+"\x00"+node.Annotations[key])))
}

func (s State) matchesCurrent(node *corev1.Node, key string) bool {
	if s.Request != nil && s.NodeUID != "" && s.NodeUID == node.UID {
		value, err := s.Request.Marshal()
		return err == nil && value == node.Annotations[key]
	}

	return false
}

func (s State) ownsRequest(node *corev1.Node, key string) bool {
	return node != nil && node.Annotations[key] != "" && (s.matchesCurrent(node, key) ||
		s.PreviousRequest != "" && s.PreviousRequest == requestFingerprint(node, key))
}

func (s State) foreignRequest(node *corev1.Node, key string) bool {
	if node == nil || key == "" || key == defaultRequestKey {
		return false
	}

	_, present := node.Annotations[key]

	return present && (s.RequestKey != key || !s.ownsRequest(node, key))
}

// syncNode gives the Node the taint and request its state calls for. It clears
// our request on Idle or Held, so an agent that starts late can't act on
// an old one, and take a grant nothing ends. Otherwise a request stays until
// the next: the agent's statuses refer to it. A request goes only to the Node
// its update started on: a Node rebuilt since may report the update's commit,
// but must not be asked to carry out a step its predecessor was drained for.
// A request is written only with writeRequest, once the pass has checked its
// deadlines. While the node uses a slot or is held, it also carries
// Karpenter's do-not-disrupt, unless something else set it, which the service
// then leaves alone.
func (r *Reconciler) syncNode(ctx context.Context, node *corev1.Node, state State, writeRequest bool) error {
	if node == nil {
		return nil
	}

	patched := node.DeepCopy()
	setTaint(patched, state.Tainted())

	if patched.Annotations == nil {
		patched.Annotations = map[string]string{}
	}

	switch request := state.RequestToWrite(); {
	case state.foreignRequest(node, r.Keys.Request):
		// A custom key can outlive its previous writer. Never claim it.
	case request != nil && state.NodeUID != "" && node.UID != state.NodeUID:
		// Not this Node's update: leave its annotations alone.
	case request != nil && !writeRequest:
		// Not yet: its deadline may have passed.
	case request != nil:
		value, err := request.Marshal()
		if err != nil {
			return err
		}

		patched.Annotations[r.Keys.Request] = value
	case state.Phase == PhaseIdle || state.Phase == PhaseHeld:
		delete(patched.Annotations, r.Keys.Request)
	}

	protect := state.DoNotDisrupt()
	if state.diagnostic() {
		control, err := r.Policies.control(ctx)
		if err == nil && !control.Enabled {
			protect = false
		}
	}

	for _, protection := range autoscalerProtections {
		_, set := patched.Annotations[protection.annotation]
		_, ours := patched.Annotations[protection.marker]

		switch keep := protect; {
		case keep && !set:
			patched.Annotations[protection.annotation] = "true"
			patched.Annotations[protection.marker] = "true"
		case !keep && ours:
			delete(patched.Annotations, protection.annotation)
			delete(patched.Annotations, protection.marker)
		}
	}

	return r.patchNode(ctx, node, patched)
}

// autoscalerProtection is a Node annotation that keeps an autoscaler from
// removing the node, and the marker that shows the service set it.
type autoscalerProtection struct{ annotation, marker string }

// autoscalerProtections keep Karpenter and the Cluster Autoscaler from removing
// a node that updates or is held. Each is set and removed on its own, so one
// something else set stays, whichever autoscaler it's for.
var autoscalerProtections = []autoscalerProtection{
	{annotation: names.KarpenterDoNotDisrupt, marker: names.DoNotDisruptAnnotation},
	{annotation: names.ClusterAutoscalerScaleDownDisabled, marker: names.ScaleDownDisabledAnnotation},
}

// patchNode writes the changes from node to patched, if any. The patch
// carries the Node's resourceVersion.
func (r *Reconciler) patchNode(ctx context.Context, node, patched *corev1.Node) error {
	if maps.Equal(patched.Annotations, node.Annotations) && hasTaint(patched) == hasTaint(node) {
		return nil
	}

	if err := r.Client.Patch(ctx, patched, client.MergeFromWithOptions(node, client.MergeFromWithOptimisticLock{})); err != nil {
		return fmt.Errorf("patch Node %s: %w", node.Name, err)
	}

	*node = *patched

	return nil
}

// logNodeWriteFailure logs a Node write that failed. A conflict, a Node that
// changed since the pass read it, is routine, and the next pass writes the
// Node, so it's logged only at debug level.
func logNodeWriteFailure(ctx context.Context, err error, msg string) {
	if apierrors.IsConflict(err) {
		log.FromContext(ctx).V(1).Info(msg, "err", err)

		return
	}

	log.FromContext(ctx).Error(err, msg)
}

func hasTaint(node *corev1.Node) bool {
	for _, taint := range node.Spec.Taints {
		if taint.Key == names.UpdatingTaint {
			return true
		}
	}

	return false
}

// setTaint adds or removes the updating taint, leaving every other taint.
func setTaint(node *corev1.Node, tainted bool) {
	if hasTaint(node) == tainted {
		return
	}

	if tainted {
		node.Spec.Taints = append(node.Spec.Taints, corev1.Taint{Key: names.UpdatingTaint, Effect: corev1.TaintEffectNoSchedule})

		return
	}

	taints := node.Spec.Taints[:0:0]
	for _, taint := range node.Spec.Taints {
		if taint.Key != names.UpdatingTaint {
			taints = append(taints, taint)
		}
	}

	node.Spec.Taints = taints
}
