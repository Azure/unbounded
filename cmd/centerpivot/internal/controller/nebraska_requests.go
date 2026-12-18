// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"fmt"

	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/controller-runtime/pkg/client"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/names"
	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
)

// checkFor returns the update check to send as the node, for its app.
func (r *Reconciler) checkFor(p *pass) (omaha.Check, error) {
	info, err := agentInfoOf(p.node)
	if err != nil {
		return omaha.Check{}, err
	}

	app, err := p.settings.AppFor(p.node.Labels)
	if err != nil {
		return omaha.Check{}, err
	}

	track := p.node.Labels[names.TrackLabel]
	if track == "" {
		track = app.DefaultTrack
	}

	if track == "" {
		return omaha.Check{}, fmt.Errorf("the node has no track, and app %s no default track", app.Name)
	}

	arch, err := omaha.Arch(p.node.Labels[corev1.LabelArchStable])
	if err != nil {
		return omaha.Check{}, err
	}

	return omaha.Check{
		Server:    p.settings.Server,
		AppID:     app.AppID,
		Track:     track,
		MachineID: info.MachineID,
		Version:   info.CurrentVersion,
		Arch:      arch,
	}, nil
}

func (r *Reconciler) updateCheck(ctx context.Context, p *pass, check omaha.Check) (omaha.Result, error) {
	ca, err := r.ca(ctx, p.settings)
	if err != nil {
		return omaha.Result{}, err
	}

	return r.Nebraska.UpdateCheck(ctx, ca, check)
}

func (r *Reconciler) reportFailure(ctx context.Context, p *pass, grant *Grant) error {
	ca, err := r.ca(ctx, p.settings)
	if err != nil {
		return err
	}

	if err := r.Nebraska.ReportFailure(ctx, ca, grant.check()); err != nil {
		return fmt.Errorf("end the update grant of Machine %s: %w", p.machine.Name, err)
	}

	return nil
}

// ca returns the certificates that sign Nebraska's, from the policy's CA
// ConfigMap, or none, for the system's. A ConfigMap the policy names must hold
// them: leaving it out is how a policy asks for the system's.
func (r *Reconciler) ca(ctx context.Context, settings Settings) (string, error) {
	if settings.CAConfigMap == "" {
		return "", nil
	}

	var configMap corev1.ConfigMap
	if err := r.Reader.Get(ctx, client.ObjectKey{Namespace: r.Namespace, Name: settings.CAConfigMap}, &configMap); err != nil {
		return "", fmt.Errorf("get CA ConfigMap %s/%s: %w", r.Namespace, settings.CAConfigMap, err)
	}

	ca := configMap.Data["ca.crt"]
	if _, err := certPool(ca); err != nil {
		return "", fmt.Errorf("CA ConfigMap %s/%s: %w", r.Namespace, settings.CAConfigMap, err)
	}

	return ca, nil
}
