// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operatorapi

import (
	"encoding/json"
	"slices"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
)

// GrantFinalizer keeps a Machine until centerpivot releases its Nebraska grant.
const GrantFinalizer = names.GrantFinalizer

const StateProtection = "centerpivot-machine-state-protection"

// MachineBlocker reports why a controller must stay available. An empty
// result permits removal only after checking the Node side independently.
func MachineBlocker(m *metav1.PartialObjectMetadata) string {
	value, ok := m.Annotations[StateAnnotation]
	if slices.Contains(m.Finalizers, GrantFinalizer) {
		return "finalizer"
	}

	if !ok {
		return ""
	}

	var state struct {
		Phase, HeldApp, Policy               string
		Workloads                            []struct{}
		Grant, Confirm, EndGrant, LateReport *struct{}
		KeepSlot, KeepTaint                  bool
		Admission                            *struct{ Revision string }
		Timing                               *struct{ Update int64 }
	}
	if err := json.Unmarshal([]byte(value), &state); err != nil {
		return "unreadable"
	}

	switch state.Phase {
	case "Checking", "Staging", "Draining", "Finalizing", "Restarting", "Recovering":
		return state.Phase
	case "Idle", "Held":
	default:
		return "unreadable"
	}

	switch {
	case state.HeldApp != "":
		return "application hold"
	case state.Grant != nil || state.Confirm != nil || state.EndGrant != nil:
		return "grant"
	case state.LateReport != nil:
		return "uncertain reboot"
	case state.KeepSlot || state.KeepTaint:
		return "retained slot"
	case len(state.Workloads) > 0:
		return "workload recovery"
	case state.Phase == "Held" && (state.Policy == "" || state.Admission == nil || state.Admission.Revision == "" || state.Timing == nil || state.Timing.Update <= 0):
		return "unreadable"
	}

	return ""
}

// NodeBlocker checks the operator installation's reserved request key and
// only Centerpivot's own markers. Other autoscaler annotations are unrelated.
func NodeBlocker(node *corev1.Node) string {
	for _, taint := range node.Spec.Taints {
		if taint.Key == names.UpdatingTaint {
			return "updating taint"
		}
	}

	if _, ok := node.Annotations[names.Prefix+"/update-request"]; ok {
		return "update request"
	}

	for _, key := range []string{names.DoNotDisruptAnnotation, names.ScaleDownDisabledAnnotation} {
		if _, ok := node.Annotations[key]; ok {
			return "autoscaler protection"
		}
	}

	return ""
}
