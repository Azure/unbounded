// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package daemon

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"time"

	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/util/wait"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/manager"

	"github.com/Azure/unbounded/pkg/agent/goalstates"
)

const (
	hostOSImageAnnotation  = "unbounded-cloud.io/host-os-image"
	agentVersionAnnotation = "unbounded-cloud.io/agent-version"
)

// NodeFactsOptions configures reporting on the local Node.
type NodeFactsOptions struct {
	AgentVersion   string        // Running binary identity in <product>/<version> form.
	ReportInterval time.Duration // Zero disables reporting.
}

// Validate requires a nonnegative interval and a version when reporting is enabled.
func (opts NodeFactsOptions) Validate() error {
	if opts.ReportInterval < 0 {
		return errors.New("node facts report interval must not be negative")
	}

	if opts.ReportInterval > 0 && opts.AgentVersion == "" {
		return errors.New("node facts agent version is required")
	}

	return nil
}

// SetupNodeFacts registers a best-effort publisher. The manager must already
// scope its Node cache to nodeName.
func SetupNodeFacts(mgr ctrl.Manager, log *slog.Logger, nodeName string, opts NodeFactsOptions) error {
	if err := opts.Validate(); err != nil {
		return err
	}

	if opts.ReportInterval == 0 {
		log.Info("Node facts reporting disabled", "node", nodeName)
		return nil
	}

	p := nodeFactsPublisher{
		client:        mgr.GetClient(),
		nodeName:      nodeName,
		agentVersion:  opts.AgentVersion,
		readOSRelease: goalstates.HostOSReleaseValues,
	}

	return mgr.Add(manager.RunnableFunc(func(ctx context.Context) error {
		wait.UntilWithContext(ctx, func(ctx context.Context) {
			if err := p.sync(ctx); err != nil && ctx.Err() == nil {
				log.Warn("failed to report Node facts", "node", nodeName, "error", err)
			}
		}, opts.ReportInterval)

		return nil
	}))
}

type nodeFactsPublisher struct {
	client        client.Client
	nodeName      string
	agentVersion  string
	readOSRelease func() (map[string]string, error)
}

func (p *nodeFactsPublisher) sync(ctx context.Context) error {
	var node corev1.Node
	if err := p.client.Get(ctx, client.ObjectKey{Name: p.nodeName}, &node); err != nil {
		return client.IgnoreNotFound(err)
	}

	annotationsToSet := map[string]string{agentVersionAnnotation: p.agentVersion}

	// Use the host's PRETTY_NAME, matching the format of kubelet's OS image.
	// cAdvisor: https://github.com/google/cadvisor/blob/v0.56.2/machine/operatingsystem_unix.go#L29-L53
	// Kubelet: https://github.com/kubernetes/kubernetes/blob/v1.36.2/pkg/kubelet/nodestatus/setters.go#L342-L353
	osRelease, readErr := p.readOSRelease()
	if readErr != nil {
		readErr = fmt.Errorf("read host OS release: %w", readErr)
	} else if image := osRelease["PRETTY_NAME"]; image != "" {
		annotationsToSet[hostOSImageAnnotation] = image
	}

	for key, value := range annotationsToSet {
		if node.Annotations[key] == value {
			delete(annotationsToSet, key)
		}
	}

	if len(annotationsToSet) == 0 {
		return readErr
	}

	before := node.DeepCopy()
	if node.Annotations == nil {
		node.Annotations = annotationsToSet
	} else {
		maps.Copy(node.Annotations, annotationsToSet)
	}

	patch := client.MergeFromWithOptions(before, client.MergeFromWithOptimisticLock{})
	patchErr := p.client.Patch(ctx, &node, patch)

	return errors.Join(readErr, client.IgnoreNotFound(patchErr))
}
