// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package centerpivot installs centerpivot, which updates Azure Container Linux
// nodes from Nebraska, while any Site enables it, and reports held nodes in the
// CenterPivotReady condition.
package centerpivot

import (
	"cmp"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/url"
	"slices"
	"strings"
	"time"

	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/predicate"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	"github.com/Azure/unbounded/cmd/centerpivot/operatorapi"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	centerpivotmanifests "github.com/Azure/unbounded/deploy/centerpivot"
)

const (
	name                 = "centerpivot"
	nodeInfoName         = "centerpivot-node-info"
	configHashAnnotation = "unbounded-cloud.io/centerpivot-config-hash"

	// ReasonUpdatesHeld reports that no update of an app starts while a node
	// that restarted into a new version of it is held.
	ReasonUpdatesHeld = "UpdatesHeld"
	// ReasonGrantsNotEnded reports that centerpivot hasn't been able to end a
	// node's Nebraska grant for a while, which may block other updates.
	ReasonGrantsNotEnded = "GrantsNotEnded"

	// grantsStuckAfter is how long centerpivot may try to end a grant before
	// the condition reports it: one is normally ended at the next pass.
	grantsStuckAfter = 10 * time.Minute
	// Give in-flight checks time to record their grants before pruning a
	// source. Always confirm against live inventory after this interval.
	shutdownFence = 2 * time.Minute
	shutdownPoll  = 30 * time.Second
)

// Component reconciles the centerpivot cluster singleton.
type Component struct {
	// now is the clock for how long a grant has been ended; time.Now if nil.
	now func() time.Time
}

// New returns the centerpivot cluster component.
func New() component.ClusterComponent { return Component{} }

func (Component) Name() string          { return name }
func (Component) ConditionType() string { return "CenterPivotReady" }

func (c Component) clock() time.Time {
	if c.now != nil {
		return c.now()
	}

	return time.Now().UTC()
}

// EnabledFor reports whether a Site requests the shared installation.
func EnabledFor(site *unboundedv1alpha3.Site) bool {
	return site.Spec.CenterPivotEnabled()
}

// Plan installs a singleton. Sites have no role in policy membership.
func (c Component) Plan(ctx context.Context, env *component.Env, sites []unboundedv1alpha3.Site) (*component.Plan, component.Result, error) {
	enabled := false

	for i := range sites {
		if EnabledFor(&sites[i]) && sites[i].DeletionTimestamp.IsZero() {
			enabled = true
			break
		}
	}

	var installed corev1.ConfigMap

	err := env.LiveReader().Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: name}, &installed)
	if client.IgnoreNotFound(err) != nil {
		return nil, component.Result{}, err
	}

	if err == nil && installed.Labels[ownerLabel] != operatorOwner {
		if enabled {
			return nil, component.NotReady("InstallationConflict", "an independent centerpivot installation already exists"), nil
		}

		return component.NewPlan(), component.Disabled("independent installation"), nil
	}

	if !enabled && apierrors.IsNotFound(err) {
		return component.NewPlan(), component.Disabled("no Site enables centerpivot"), nil
	}

	var admin corev1.ConfigMap

	policyErr := env.LiveReader().Get(ctx, client.ObjectKey{Namespace: env.Namespace, Name: operatorapi.PolicyConfigMap}, &admin)

	var sources []operatorapi.Source
	if policyErr == nil {
		// Invalid entries are reported, but other policies still receive permissions.
		sources, policyErr = operatorapi.PolicySources([]byte(admin.Data[operatorapi.PolicyKey]))
	}

	if !enabled {
		sources = nil
	}

	control := operatorapi.Control{Enabled: enabled, Allowed: sources}
	now := c.clock()

	if installed.Data != nil {
		previous, err := operatorapi.ReadControl(installed.Data[operatorapi.ControlKey])
		if err != nil {
			// Repair only from administrator-approved sources. Never derive
			// a new permission from a Machine when the prior list is unknown.
			previous = operatorapi.Control{}
		}

		if !enabled {
			control.ShutdownSince = previous.ShutdownSince
			if control.ShutdownSince.IsZero() {
				control.ShutdownSince = now
			}
		}

		control.RetainUntil = previous.RetainUntil
		for _, old := range previous.AdmissionSources() {
			if slices.Contains(sources, old) {
				continue
			}

			control.Retained = append(control.Retained, old)
			if slices.Contains(previous.Allowed, old) {
				control.RetainUntil = now.Add(shutdownFence)
			}
		}

		if enabled && len(control.Retained) > 0 && !now.Before(control.RetainUntil) {
			active, err := machineMetadata(ctx, env.LiveReader())
			if err != nil {
				return nil, component.Result{}, err
			}

			control.Retained = operatorapi.RetainSources(nil, control.Retained, active.Items)
		}

		if len(control.Retained) == 0 {
			control.RetainUntil = time.Time{}
		}
	}

	plan, err := c.installPlan(env, control)
	if err != nil {
		return nil, component.Result{}, err
	}

	if !enabled {
		return plan, component.NotReadyAfter("ShuttingDown", "new updates are disabled; retaining the controller for cleanup", 30*time.Second), nil
	}

	result, err := c.statusResult(ctx, env)
	if err == nil && policyErr != nil {
		if result.Ready {
			result = component.NotReadyAfter("InvalidPolicies", policyErr.Error()+"; "+result.Message, shutdownPoll)
		} else {
			result.Message += "; rollout configuration: " + policyErr.Error()
		}
	}

	if len(control.Retained) > 0 && (result.RequeueAfter == 0 || result.RequeueAfter > shutdownPoll) {
		result.RequeueAfter = shutdownPoll
	}

	return plan, result, err
}

const (
	ownerLabel    = "app.kubernetes.io/managed-by"
	operatorOwner = "unbounded-operator"
)

func (c Component) installPlan(env *component.Env, control operatorapi.Control) (*component.Plan, error) {
	var configHash string

	image := env.Config.Image(name)

	objects, err := env.DecodeManifestFS(centerpivotmanifests.Manifests, func(obj *unstructured.Unstructured) error {
		switch {
		case obj.GetKind() == "ConfigMap" && obj.GetName() == name:
			config, _, err := unstructured.NestedString(obj.Object, "data", "config.yaml")
			if err != nil {
				return err
			}

			encoded := []byte(config)

			raw, err := json.Marshal(control)
			if err != nil {
				return err
			}

			if err := unstructured.SetNestedField(obj.Object, string(raw), "data", operatorapi.ControlKey); err != nil {
				return err
			}

			labels := obj.GetLabels()
			labels[ownerLabel] = operatorOwner
			obj.SetLabels(labels)

			sum := sha256.Sum256(encoded)
			configHash = hex.EncodeToString(sum[:])
		case obj.GetKind() == "Deployment" && obj.GetName() == name:
			if configHash == "" {
				return fmt.Errorf("centerpivot Deployment decoded before its ConfigMap")
			}

			if err := component.SetPodSpecImages(obj, image); err != nil {
				return fmt.Errorf("set centerpivot image: %w", err)
			}

			if err := unstructured.SetNestedField(obj.Object, configHash,
				"spec", "template", "metadata", "annotations", configHashAnnotation); err != nil {
				return fmt.Errorf("set centerpivot config hash: %w", err)
			}
		case obj.GetKind() == "DaemonSet" && obj.GetName() == nodeInfoName:
			if err := component.SetPodSpecImages(obj, image); err != nil {
				return fmt.Errorf("set centerpivot-node-info image: %w", err)
			}
		case obj.GetKind() == "ValidatingAdmissionPolicy" && obj.GetName() == operatorapi.NodePolicyName:
			if err := operatorapi.SetAllowedSources(obj, control.AdmissionSources()); err != nil {
				return err
			}
		}

		return nil
	})
	if err != nil {
		return nil, err
	}

	plan := component.NewPlan()

	var admission []component.ObjectRef

	for _, obj := range objects {
		if strings.HasPrefix(obj.GetKind(), "ValidatingAdmissionPolicy") {
			admission = append(admission, component.RefOf(obj))
		}
	}

	if len(admission) != 8 {
		return nil, fmt.Errorf("expected four centerpivot policies and bindings, got %d objects", len(admission))
	}

	for _, obj := range objects {
		op := component.Operation{Kind: component.OpApply, Object: obj, Component: c.Name()}
		if obj.GetKind() == "Deployment" || obj.GetKind() == "DaemonSet" {
			op.Overridable = true
		}

		if obj.GetKind() == "ClusterRoleBinding" {
			op.DependsOn = admission
			op.RevokeOnDependencyFailure = true
		}

		if obj.GetKind() == "ConfigMap" && control.Enabled {
			op.DependsOn = admission
		}

		plan.Add(op)
	}

	return plan, nil
}

func machineMetadata(ctx context.Context, reader client.Reader) (*metav1.PartialObjectMetadataList, error) {
	machines := &metav1.PartialObjectMetadataList{}
	machines.SetGroupVersionKind(unboundedv1alpha3.GroupVersion.WithKind("MachineList"))

	if err := reader.List(ctx, machines); err != nil {
		return nil, fmt.Errorf("list Machines: %w", err)
	}

	return machines, nil
}

// Report holds and grant failures independently of infrastructure labels.
func (c Component) statusResult(ctx context.Context, env *component.Env) (component.Result, error) {
	machines, err := machineMetadata(ctx, env.Client)
	if err != nil {
		return component.Result{}, err
	}

	now := time.Now()
	if c.now != nil {
		now = c.now()
	}

	var (
		holds   []hold
		stuck   []stuckGrant
		recheck time.Duration
	)

	for _, machine := range machines.Items {
		h, grant := operatorapi.StatusOf(machine.Annotations)

		if h != nil {
			holds = append(holds, hold{Hold: *h, machine: machine.Name})
		}

		if grant == nil || grant.Since.IsZero() {
			continue
		}

		if wait := grant.Since.Add(grantsStuckAfter).Sub(now); wait > 0 {
			if recheck == 0 || wait < recheck {
				recheck = wait
			}

			continue
		}

		stuck = append(stuck, stuckGrant{GrantToEnd: *grant, machine: machine.Name})
	}

	result := heldResult(holds)

	if result.Ready && len(stuck) > 0 {
		result = stuckResult(stuck)
	}

	result.RequeueAfter = recheck

	return result, nil
}

// heldResult reports the held nodes: the first that stops an app, or else
// the first held alone.
func heldResult(holds []hold) component.Result {
	if len(holds) == 0 {
		return component.Reconciled()
	}

	// App holds first, then by Machine.
	slices.SortFunc(holds, func(a, b hold) int {
		if (a.App == "") != (b.App == "") {
			if a.App != "" {
				return -1
			}

			return 1
		}

		return strings.Compare(a.machine, b.machine)
	})

	first := holds[0]

	// Clearing the hold forgets the rest of the state: a grant still to end,
	// which Nebraska then times out, and workloads still recovering, whose
	// slot it gives back early.
	var waiting []string
	if first.EndingGrant {
		waiting = append(waiting, "its Nebraska grant is ended")
	}

	if first.Recovering {
		waiting = append(waiting, "the workloads it moved recover")
	}

	clearHold := fmt.Sprintf("Remove its %s annotation to clear the hold", operatorapi.StateAnnotation)
	if len(waiting) > 0 {
		clearHold = fmt.Sprintf("Once %s, remove its %s annotation to clear the hold",
			strings.Join(waiting, " and "), operatorapi.StateAnnotation)
	}

	if first.Tainted {
		clearHold = "It may start from the new version at its next restart, so it keeps its taint, and its policy's " +
			"update slot, until the hold is cleared. " + clearHold
	}

	if first.App != "" {
		return component.NotReady(ReasonUpdatesHeld, fmt.Sprintf(
			"no update of app %s starts while Machine %s is held (%d held): %s. %s",
			first.App, first.machine, len(holds), first.Reason, clearHold,
		))
	}

	return component.Result{
		Ready:  true,
		Reason: component.ReasonReconciled,
		Message: fmt.Sprintf("Machine %s isn't updated while it's held (%d held): %s. %s",
			first.machine, len(holds), first.Reason, clearHold),
	}
}

// hold is a held node's Machine, and its hold.
type hold struct {
	operatorapi.Hold
	machine string
}

// stuckGrant is a grant centerpivot hasn't been able to end for a while, and
// its Machine.
type stuckGrant struct {
	operatorapi.GrantToEnd
	machine string
}

// stuckResult reports the grants centerpivot hasn't been able to end for a
// while, naming the oldest.
func stuckResult(stuck []stuckGrant) component.Result {
	slices.SortFunc(stuck, func(a, b stuckGrant) int {
		return cmp.Or(a.Since.Compare(b.Since), strings.Compare(a.machine, b.machine))
	})

	first := stuck[0]

	// The URL may carry Nebraska's Omaha secret, so only its host is named.
	server := "its Nebraska"
	if parsed, err := url.Parse(first.Server); err == nil && parsed.Host != "" {
		server = parsed.Host
	}

	return component.NotReady(ReasonGrantsNotEnded, fmt.Sprintf(
		"centerpivot hasn't been able to end Machine %s's Nebraska grant on %s since %s (%d not ended): "+
			"this may block updates from that Nebraska. Check that %s answers update requests. If multiple Machines name "+
			"this Node, correct the duplicate mapping: centerpivot can't report the grant or remove the finalizer, even after updateTimeout",
		first.machine, server, first.Since.UTC().Format(time.RFC3339), len(stuck), server))
}

// SetupWatches reconciles drift and deletion of the managed workloads and
// config, a node becoming held or no longer held, and a grant to end appearing
// or going.
func (Component) SetupWatches(b *builder.Builder, env *component.Env) {
	b.Watches(&appsv1.Deployment{}, env.RequestSingleton(),
		builder.WithPredicates(env.ManagedWorkloadPredicate(env.InNamespaceNamed(name))))
	b.Watches(&appsv1.DaemonSet{}, env.RequestSingleton(),
		builder.WithPredicates(env.ManagedWorkloadPredicate(env.InNamespaceNamed(nodeInfoName))))
	b.Watches(&corev1.ConfigMap{}, env.RequestSingleton(),
		builder.WithPredicates(env.ManagedConfigPredicate(env.InNamespaceNamed(name, operatorapi.PolicyConfigMap))))
	b.Watches(&unboundedv1alpha3.Machine{}, env.RequestSingleton(),
		builder.WithPredicates(heldChanged()), builder.OnlyMetadata)
}

// heldChanged passes Machine events that change whether, or why, a node is
// held, or whether, and since when, it has a grant to end.
func heldChanged() predicate.Predicate {
	held := func(obj client.Object) string {
		var key string

		h, grant := operatorapi.StatusOf(obj.GetAnnotations())
		if h != nil {
			key = fmt.Sprintf("held: %s: %t: %t: %t: %s", h.App, h.EndingGrant, h.Recovering, h.Tainted, h.Reason)
		}

		if grant != nil {
			key += "; ending since " + grant.Since.UTC().Format(time.RFC3339)
		}

		return key
	}

	return predicate.Funcs{
		CreateFunc:  func(ev event.CreateEvent) bool { return held(ev.Object) != "" },
		DeleteFunc:  func(ev event.DeleteEvent) bool { return held(ev.Object) != "" },
		UpdateFunc:  func(ev event.UpdateEvent) bool { return held(ev.ObjectOld) != held(ev.ObjectNew) },
		GenericFunc: func(event.GenericEvent) bool { return false },
	}
}
