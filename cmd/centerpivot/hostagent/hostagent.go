// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package hostagent applies centerpivot enrollment on worker start and reset.
package hostagent

import (
	"context"
	"log/slog"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/pkg/agent/aclupdate"
	"github.com/Azure/unbounded/pkg/agent/goalstates"
	"github.com/Azure/unbounded/pkg/agent/phases"
)

type configureTridentACLAgent struct {
	log       *slog.Logger
	goalState *goalstates.NodeStart
}

// ConfigureTridentACLAgent enables annotation-driven updates on managed ACL
// nodes and undoes the configuration when the label goes.
func ConfigureTridentACLAgent(log *slog.Logger, goalState *goalstates.NodeStart) phases.Task {
	return &configureTridentACLAgent{log: log, goalState: goalState}
}

func (t *configureTridentACLAgent) Name() string { return "configure-trident-acl-agent" }

func tridentConfig(gs *goalstates.NodeStart) aclupdate.Config {
	return aclupdate.Config{
		Enabled:          gs.Kubelet.NodeLabels[names.ManagedLabel] == "true",
		AnnotationPrefix: names.Prefix,
	}
}

// Do never fails the node's start: a node centerpivot can't update still
// runs, and centerpivot holds it when its agent doesn't answer.
func (t *configureTridentACLAgent) Do(ctx context.Context) error {
	if err := aclupdate.Reconcile(ctx, t.log, t.goalState, tridentConfig(t.goalState)); err != nil {
		t.log.Error("Configuring trident-acl-agent failed, so centerpivot can't update this node", "err", err)
	}

	return nil
}

type removeTridentACLAgentConfig struct {
	log *slog.Logger
}

// RemoveTridentACLAgentConfig undoes ConfigureTridentACLAgent when the node is
// reset, so trident-acl-agent doesn't keep restarting against a machine that's
// gone.
func RemoveTridentACLAgentConfig(log *slog.Logger) phases.Task {
	return &removeTridentACLAgentConfig{log: log}
}

func (t *removeTridentACLAgentConfig) Name() string { return "remove-trident-acl-agent-config" }

func (t *removeTridentACLAgentConfig) Do(ctx context.Context) error {
	if err := aclupdate.Remove(ctx, t.log); err != nil {
		t.log.Warn("Removing trident-acl-agent's configuration failed", "err", err)
	}

	return nil
}
