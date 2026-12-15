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
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/log"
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

// EnabledFor reports whether the Site enables centerpivot, with the Nebraska
// URL and apps it needs. It is off unless enabled is true.
func EnabledFor(site *unboundedv1alpha3.Site) bool {
	spec := site.Spec.Components.CenterPivot

	return spec != nil && unboundedv1alpha3.ComponentEnabled(&spec.SiteComponentSpec) && spec.NebraskaURL != "" && len(spec.Apps) > 0
}

// Plan applies the singleton while any Site enables it, and removes every
// resource it owns otherwise.
func (c Component) Plan(ctx context.Context, env *component.Env, sites []unboundedv1alpha3.Site) (*component.Plan, component.Result, error) {
	var sources []operatorapi.Source

	for i := range sites {
		if !EnabledFor(&sites[i]) {
			continue
		}

		spec := sites[i].Spec.Components.CenterPivot
		for _, app := range spec.Apps {
			sources = append(sources, operatorapi.Source{NebraskaURL: spec.NebraskaURL, AppID: app.AppID})
		}
	}

	if len(sources) == 0 {
		warnOnDisable(ctx, env.Client, env.Namespace)

		return cleanupPlan(env.Namespace), component.Disabled("no Site enables centerpivot"), nil
	}

	plan, err := c.installPlan(env, sources)
	if err != nil {
		return nil, component.Result{}, err
	}

	result, err := c.statusResult(ctx, env, sites)
	if err != nil {
		return nil, component.Result{}, err
	}

	return plan, result, nil
}

func (c Component) installPlan(env *component.Env, sources []operatorapi.Source) (*component.Plan, error) {
	var configHash string

	image := env.Config.Image(name)

	objects, err := env.DecodeManifestFS(centerpivotmanifests.Manifests, func(obj *unstructured.Unstructured) error {
		switch {
		case obj.GetKind() == "ConfigMap" && obj.GetName() == name:
			data, _, err := unstructured.NestedMap(obj.Object, "data")
			if err != nil {
				return fmt.Errorf("read centerpivot config: %w", err)
			}

			encoded, err := json.Marshal(data)
			if err != nil {
				return fmt.Errorf("encode centerpivot config: %w", err)
			}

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
			if err := operatorapi.SetAllowedSources(obj, sources); err != nil {
				return err
			}
		}

		return nil
	})
	if err != nil {
		return nil, err
	}

	plan := component.NewPlan()

	for _, obj := range objects {
		op := component.Operation{Kind: component.OpApply, Object: obj, Component: c.Name()}
		if obj.GetKind() == "Deployment" || obj.GetKind() == "DaemonSet" {
			op.Overridable = true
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

// warnOnDisable checks for stranded Machines only while the cached Deployment
// is still present, not on every pass in clusters without centerpivot. Log it
// even if the last Site was deleted and there's no condition to publish.
func warnOnDisable(ctx context.Context, reader client.Reader, namespace string) {
	var deployment appsv1.Deployment

	logger := log.FromContext(ctx)

	key := client.ObjectKey{Namespace: namespace, Name: name}
	if err := reader.Get(ctx, key, &deployment); err != nil {
		if client.IgnoreNotFound(err) != nil {
			logger.Info("Disabling centerpivot without checking Machines: couldn't read the Deployment", "error", err)
		}

		return
	}

	if !deployment.DeletionTimestamp.IsZero() {
		return
	}

	machines, err := machineMetadata(ctx, reader)
	if err != nil {
		logger.Info("Disabling centerpivot without checking Machines for unfinished work, grant finalizers or holds", "error", err)

		return
	}

	var (
		finalizers, holds, unfinished int
		first                         string
	)

	for _, machine := range machines.Items {
		finalized := slices.Contains(machine.Finalizers, operatorapi.GrantFinalizer)

		working, held := operatorapi.CleanupState(machine.Annotations)
		if !finalized && !held && !working {
			continue
		}

		if working {
			unfinished++
		}

		if finalized {
			finalizers++
		}

		if held {
			holds++
		}

		if first == "" || machine.Name < first {
			first = machine.Name
		}
	}

	if first != "" {
		logger.Info("Disabling centerpivot with unfinished work, grant finalizers or holds. Machine deletion may hang; "+
			"Nodes may retain update requests, taints or autoscaler protections. Inspect Machine state and hosts before manual cleanup",
			"unfinished", unfinished, "grantFinalizers", finalizers, "holds", holds, "firstMachine", first)
	}
}

// statusResult reports the nodes held, and the grants centerpivot hasn't been
// able to end for a while, in Sites that enable centerpivot. A hold that stops
// an app, because a node restarted into a version that may be bad, makes the
// condition false, and so does a grant not ended, which may block updates
// from its Nebraska; a hold of a node alone is named in the message.
// A grant being ended is looked at again when it would have taken too long.
func (c Component) statusResult(ctx context.Context, env *component.Env, sites []unboundedv1alpha3.Site) (component.Result, error) {
	enabled := map[string]bool{}

	for i := range sites {
		if EnabledFor(&sites[i]) {
			enabled[sites[i].Name] = true
		}
	}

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
		h, held := operatorapi.HoldOf(machine.Annotations)
		grant, ending := operatorapi.GrantToEndOf(machine.Annotations)

		// The Site whose slot the node took, as the state records it, even
		// on a Machine without a site label, or else the Machine's label. A
		// hold whose Site can't be told, as one whose state can't be read
		// on an unlabeled Machine, is reported anyway.
		site := machine.Labels[unboundedv1alpha3.MachineSiteLabelKey]

		switch {
		case held && h.Site != "":
			site = h.Site
		case ending && grant.Site != "":
			site = grant.Site
		}

		if site != "" && !enabled[site] {
			continue
		}

		if held {
			holds = append(holds, hold{Hold: h, machine: machine.Name})
		}

		if !ending || grant.Since.IsZero() {
			continue
		}

		if wait := grant.Since.Add(grantsStuckAfter).Sub(now); wait > 0 {
			if recheck == 0 || wait < recheck {
				recheck = wait
			}

			continue
		}

		stuck = append(stuck, stuckGrant{GrantToEnd: grant, machine: machine.Name})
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
		clearHold = "It may start from the new version at its next restart, so it keeps its taint, and its Site's " +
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

func cleanupPlan(namespace string) *component.Plan {
	plan := component.NewPlan()

	for _, obj := range []struct {
		kind, api, name, namespace string
	}{
		{kind: "Deployment", api: "apps/v1", name: name, namespace: namespace},
		{kind: "DaemonSet", api: "apps/v1", name: nodeInfoName, namespace: namespace},
		{kind: "ConfigMap", api: "v1", name: name, namespace: namespace},
		{kind: "ValidatingAdmissionPolicyBinding", api: "admissionregistration.k8s.io/v1", name: operatorapi.NodePolicyName},
		{kind: "ValidatingAdmissionPolicy", api: "admissionregistration.k8s.io/v1", name: operatorapi.NodePolicyName},
		{kind: "ValidatingAdmissionPolicyBinding", api: "admissionregistration.k8s.io/v1", name: "centerpivot-machine-restriction"},
		{kind: "ValidatingAdmissionPolicy", api: "admissionregistration.k8s.io/v1", name: "centerpivot-machine-restriction"},
		{kind: "ValidatingAdmissionPolicyBinding", api: "admissionregistration.k8s.io/v1", name: "centerpivot-machine-state-protection"},
		{kind: "ValidatingAdmissionPolicy", api: "admissionregistration.k8s.io/v1", name: "centerpivot-machine-state-protection"},
		{kind: "ValidatingAdmissionPolicyBinding", api: "admissionregistration.k8s.io/v1", name: "centerpivot-node-info-restriction"},
		{kind: "ValidatingAdmissionPolicy", api: "admissionregistration.k8s.io/v1", name: "centerpivot-node-info-restriction"},
		{kind: "RoleBinding", api: "rbac.authorization.k8s.io/v1", name: name, namespace: namespace},
		{kind: "Role", api: "rbac.authorization.k8s.io/v1", name: name, namespace: namespace},
		{kind: "ClusterRoleBinding", api: "rbac.authorization.k8s.io/v1", name: name},
		{kind: "ClusterRole", api: "rbac.authorization.k8s.io/v1", name: name},
		{kind: "ClusterRoleBinding", api: "rbac.authorization.k8s.io/v1", name: nodeInfoName},
		{kind: "ClusterRole", api: "rbac.authorization.k8s.io/v1", name: nodeInfoName},
		{kind: "ServiceAccount", api: "v1", name: name, namespace: namespace},
		{kind: "ServiceAccount", api: "v1", name: nodeInfoName, namespace: namespace},
	} {
		u := &unstructured.Unstructured{}
		u.SetAPIVersion(obj.api)
		u.SetKind(obj.kind)
		u.SetName(obj.name)
		u.SetNamespace(obj.namespace)
		plan.Add(component.Operation{Kind: component.OpDelete, Object: u, Component: name})
	}

	return plan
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
		builder.WithPredicates(env.ManagedConfigPredicate(env.InNamespaceNamed(name))))
	b.Watches(&unboundedv1alpha3.Machine{}, env.RequestSingleton(),
		builder.WithPredicates(heldChanged()), builder.OnlyMetadata)
}

// heldChanged passes Machine events that change whether, or why, a node is
// held, or whether, and since when, it has a grant to end.
func heldChanged() predicate.Predicate {
	held := func(obj client.Object) string {
		var key string

		if h, ok := operatorapi.HoldOf(obj.GetAnnotations()); ok {
			key = fmt.Sprintf("held: %s: %t: %t: %t: %s", h.App, h.EndingGrant, h.Recovering, h.Tainted, h.Reason)
		}

		if grant, ok := operatorapi.GrantToEndOf(obj.GetAnnotations()); ok {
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
