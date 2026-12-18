// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"fmt"

	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
)

// MachineNodeIndex indexes Machines by the name of their Node.
const MachineNodeIndex = "centerpivot.nodeName"

// IndexMachineNode is the MachineNodeIndex function.
func IndexMachineNode(obj client.Object) []string {
	machine, ok := obj.(*unboundedv1alpha3.Machine)
	if !ok {
		return nil
	}

	return []string{machine.NodeName()}
}

func (r *Reconciler) machineFor(ctx context.Context, nodeName string) (*unboundedv1alpha3.Machine, error) {
	var machines unboundedv1alpha3.MachineList
	if err := r.Client.List(ctx, &machines, client.MatchingFields{MachineNodeIndex: nodeName}); err != nil {
		return nil, fmt.Errorf("list the Machines of Node %s: %w", nodeName, err)
	}

	if len(machines.Items) != 1 {
		return nil, nil
	}

	return &machines.Items[0], nil
}

func appName(p *pass) string {
	if p.state.Admission != nil {
		return p.state.Admission.App
	}

	return ""
}

func ready(node *corev1.Node) bool {
	for _, condition := range node.Status.Conditions {
		if condition.Type == corev1.NodeReady {
			return condition.Status == corev1.ConditionTrue
		}
	}

	return false
}
