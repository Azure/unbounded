// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package gantry implements the gantry peer-to-peer OCI distribution cluster
// component. Gantry runs one agent DaemonSet per node fronting containerd's
// image pulls, so it is reconciled as a cluster singleton. Unlike the other
// components it defaults to enabled: it is deployed unless every Site explicitly
// opts out via spec.components.gantry.enabled=false.
//
// The unbounded agent manages the per-node containerd mirror wiring. The
// operator also reconciles optional ACR kubelet authentication on AKS Flex nodes
// when an administrator explicitly enables managed authentication.
//
// When ClusterCache/gantry exists, the operator switches an installation it
// reconciles to the Racer backend: Gantry then serves registry content
// through Racer and runs only where the Racer dataplane runs. The cache never
// installs Gantry by itself.
package gantry

import (
	"context"
	"fmt"
	"maps"
	"strconv"
	"strings"

	appsv1 "k8s.io/api/apps/v1"
	coordinationv1 "k8s.io/api/coordination/v1"
	corev1 "k8s.io/api/core/v1"
	rbacv1 "k8s.io/api/rbac/v1"
	schedulingv1 "k8s.io/api/scheduling/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"sigs.k8s.io/controller-runtime/pkg/builder"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/event"
	"sigs.k8s.io/controller-runtime/pkg/predicate"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
	racerv1 "github.com/Azure/unbounded/api/racer/v1alpha1"
	"github.com/Azure/unbounded/cmd/unbounded-operator/confighash"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/workload"
	gantrymanifests "github.com/Azure/unbounded/deploy/gantry"
	"github.com/Azure/unbounded/internal/registryauth"
)

const (
	daemonSetName     = "gantry"
	configName        = "gantry-config"
	priorityClassName = "gantry-low"

	installationManagerAnnotation = "gantry.unbounded-cloud.io/manager"
	installationManagerOperator   = "unbounded-operator"
	installationManagerHelm       = "helm"
	reasonInstallationConflict    = "InstallationConflict"

	// imageRepository is the operator-managed image repository for the gantry
	// agent. The operator derives the full reference at reconcile time via
	// component.Config.Image so gantry is version-matched to the operator like
	// the other components.
	imageRepository = "gantry"

	// agentContainerName and initContainerName are the gantry agent's main
	// container and the init container that prepares its identity directory.
	// Both run the gantry image, so only they carry the operator-managed image;
	// any other container in the DaemonSet, such as one added by a workload
	// override, keeps its own image.
	agentContainerName                = "gantry"
	initContainerName                 = "gantry-init"
	overlayBDConfigDaemonSetName      = "gantry-overlaybd-config"
	overlayBDConfigContainerName      = "configure"
	overlayBDSnapshotterContainerName = "snapshotter"
	overlayBDConfigImageRepository    = "gantry-node-config"
	artifactStreamingEnabledEnv       = "GANTRY_ARTIFACT_STREAMING_ENABLED"
	nodeAuthPathEnv                   = "GANTRY_NODE_AUTH_PATH"
	nodeAuthTokenPathEnv              = "GANTRY_NODE_AUTH_TOKEN_PATH"
	nodeAuthConfigPath                = "/etc/gantry/" + registryauth.ConfigKey
	identityTokenVolumeName           = "acr-identity-token"
	identityTokenMountPath            = "/var/run/secrets/gantry-acr"
	identityTokenFileName             = "token"
	identityTokenFilePath             = identityTokenMountPath + "/" + identityTokenFileName
	identityTokenExpirationSeconds    = int64(3600)

	// legacyNodeConfigName and legacyNodeConfigDaemonSetName were installed by
	// older operator versions. The unbounded agent owns this host configuration.
	legacyNodeConfigName          = "gantry-containerd-hosts"
	legacyNodeConfigDaemonSetName = "gantry-containerd-config"

	// legacyAgentClusterRoleName granted the agent list/watch on Nodes for the
	// membership informer that the Lease-chair design removed.
	legacyAgentClusterRoleName = "gantry-agent"

	configHashAnnotation = "unbounded-cloud.io/gantry-config-hash"
)

var operatorManifestFiles = map[string]struct{}{
	"configmap.yaml":         {},
	"daemonset.yaml":         {},
	"overlaybd-config.yaml":  {},
	"rendezvous-leases.yaml": {},
	"serviceaccount.yaml":    {},
}

type artifactStreamingConfig struct {
	Enabled               bool
	NodeSelector          map[string]string
	IdentityTokenAudience string
}

// Component reconciles the gantry cluster singleton.
type Component struct {
	legacyRegistryAuth *legacyRetirement
}

// New returns the gantry cluster component.
func New() component.ClusterComponent { return Component{legacyRegistryAuth: &legacyRetirement{}} }

// Name implements component.ClusterComponent.
func (Component) Name() string { return "gantry" }

// ConditionType implements component.ClusterComponent.
func (Component) ConditionType() string { return "GantryReady" }

// EnabledFor reports whether a Site enables the gantry component. Gantry
// defaults to enabled: only an explicit enabled=false opts a Site out.
func EnabledFor(site *unboundedv1alpha3.Site) bool {
	g := site.Spec.Components.Gantry
	if g == nil || g.Enabled == nil {
		return true
	}

	return *g.Enabled
}

// Reconcile deploys the gantry cluster singleton whenever at least one Site does
// not opt out and keeps an existing installation reconciled when every Site opts
// out.
func (c Component) Plan(ctx context.Context, env *component.Env, sites []unboundedv1alpha3.Site) (*component.Plan, component.Result, error) {
	plan := component.NewPlan()
	enabled := false

	for i := range sites {
		if EnabledFor(&sites[i]) {
			enabled = true
			break
		}
	}

	artifactStreaming, err := resolveArtifactStreaming(sites)
	if err != nil {
		return nil, component.Result{}, err
	}

	installationManager, err := detectInstallationManager(ctx, env)
	if err != nil {
		return nil, component.Result{}, err
	}

	if installationManager != "" && installationManager != installationManagerOperator {
		if !enabled {
			return plan, component.Disabled("no site enables gantry; external Gantry installation is not managed"), nil
		}

		message := fmt.Sprintf(
			"PriorityClass/%s is managed by %q; uninstall the existing Gantry installation before enabling operator-managed Gantry",
			priorityClassName,
			installationManager,
		)

		return plan, component.NotReady(reasonInstallationConflict, message), nil
	}

	// The legacy node config is removed before anything else is applied, and
	// the applies depend on those deletes, so a failure to remove the legacy
	// DaemonSet does not race the replacement into the cluster alongside it.
	legacy := legacyCleanupOperations(c.Name(), env.Namespace)
	if !artifactStreaming.Enabled {
		legacy = append(legacy, component.DeleteOperation(&appsv1.DaemonSet{
			TypeMeta:   metav1.TypeMeta{APIVersion: "apps/v1", Kind: "DaemonSet"},
			ObjectMeta: metav1.ObjectMeta{Namespace: env.Namespace, Name: overlayBDConfigDaemonSetName},
		}, c.Name(), ""))
	}

	plan.Add(legacy...)

	legacyRefs := make([]component.ObjectRef, 0, len(legacy))
	for _, op := range legacy {
		legacyRefs = append(legacyRefs, op.Ref())
	}

	if !enabled {
		// Keep gantry installed once the operator has taken ownership; automatic
		// singleton removal is surprising. A future explicit uninstall flow
		// should handle removal.
		retained, err := resourcesExist(ctx, env)
		if err != nil {
			return nil, component.Result{}, err
		}

		if !retained {
			return plan, component.Disabled("no site enables gantry"), nil
		}
	}

	configHash, configMap, configOp, err := planConfig(ctx, env)
	if err != nil {
		return nil, component.Result{}, err
	}

	if artifactStreaming.Enabled && configMap != nil {
		authCfg, authErr := registryauth.Derive(configMap.Data["config.yaml"], configMap.Data[registryauth.ConfigKey])
		if authErr != nil {
			return nil, component.Result{}, authErr
		}

		if authCfg.Mode == registryauth.IdentityBindingMode {
			artifactStreaming.IdentityTokenAudience = authCfg.Audience
		}
	}

	dependsOn := legacyRefs

	if configOp != nil {
		plan.Add(*configOp)

		dependsOn = append(dependsOn, configOp.Ref())
	}

	// ClusterCache/gantry only reconfigures a Gantry installation the operator
	// already reconciles; it never installs Gantry on its own.
	racerRequested, racerConflict, racerPlacement, err := racerMode(ctx, env)
	if err != nil {
		return nil, component.Result{}, err
	}

	if artifactStreaming.Enabled && racerRequested {
		return nil, component.Result{}, fmt.Errorf("artifact streaming cannot be combined with the Racer backend selected by ClusterCache/%s", racerCacheName)
	}

	objects, err := decodeManifests(env, applyMutator(
		env.Config.Image(imageRepository),
		env.Config.Image(overlayBDConfigImageRepository),
		configHash,
		artifactStreaming,
		racerPlacement,
	))
	if err != nil {
		return nil, component.Result{}, err
	}

	result := component.Reconciled()
	if racerConflict {
		// The agent is still applied, in default mode.
		result = racerOriginConflict()
	}

	for _, obj := range objects {
		agent := obj.GetKind() == "DaemonSet" && obj.GetName() == daemonSetName
		if agent && racerRequested && racerPlacement == nil {
			// Leave the agent as it is until the dataplane placement is known.
			result = racerPending()

			continue
		}

		kind := component.OpApply

		if obj.GetKind() == "Lease" && strings.HasPrefix(obj.GetName(), "gantry-chair-") {
			var existing coordinationv1.Lease
			if err := env.Client.Get(ctx, client.ObjectKeyFromObject(obj), &existing); err == nil {
				continue
			} else if !apierrors.IsNotFound(err) {
				return nil, component.Result{}, fmt.Errorf("read chair Lease/%s: %w", obj.GetName(), err)
			}

			kind = component.OpCreateIfAbsent
		}

		op := component.Operation{
			Kind:      kind,
			Object:    obj,
			Component: c.Name(),
			DependsOn: dependsOn,
		}

		if agent || obj.GetKind() == "DaemonSet" && obj.GetName() == overlayBDConfigDaemonSetName {
			op.Overridable = true
		}

		plan.Add(op)
	}

	authOperations, authResult, err := planRegistryAuth(ctx, env, c.legacyRegistryAuth)
	if err != nil {
		return nil, component.Result{}, err
	}

	for _, op := range authOperations {
		op.DependsOn = append(op.DependsOn, dependsOn...)
		plan.Add(op)
	}

	if result.Ready && authResult != nil {
		result = *authResult
	}

	return plan, result, nil
}

func resolveArtifactStreaming(sites []unboundedv1alpha3.Site) (artifactStreamingConfig, error) {
	var resolved artifactStreamingConfig

	for index := range sites {
		site := &sites[index]

		gantry := site.Spec.Components.Gantry
		if gantry == nil || gantry.ArtifactStreaming == nil || !gantry.ArtifactStreaming.Enabled {
			continue
		}

		if !EnabledFor(site) {
			return artifactStreamingConfig{}, fmt.Errorf("site/%s enables gantry artifactStreaming while gantry is disabled", site.Name)
		}

		selector := gantry.ArtifactStreaming.NodeSelector
		if len(selector) == 0 {
			return artifactStreamingConfig{}, fmt.Errorf("site/%s gantry artifactStreaming requires nodeSelector", site.Name)
		}

		if !resolved.Enabled {
			resolved = artifactStreamingConfig{Enabled: true, NodeSelector: maps.Clone(selector)}

			continue
		}

		if !maps.Equal(resolved.NodeSelector, selector) {
			return artifactStreamingConfig{}, fmt.Errorf("site/%s gantry artifactStreaming nodeSelector conflicts with another Site", site.Name)
		}
	}

	return resolved, nil
}

// SetupWatches reconciles Gantry on changes to its active resources and when
// legacy node-config resources appear so they can be removed.
func (Component) SetupWatches(b *builder.Builder, env *component.Env) {
	// The singleton request already fans out to every Site, so enqueuing
	// the Sites as well would run one redundant pass per Site for a single
	// ConfigMap edit.
	b.Watches(&corev1.ConfigMap{}, env.RequestSingleton(),
		builder.WithPredicates(env.ManagedConfigPredicate(env.InNamespaceNamed(configName, legacyNodeConfigName, registryAuthName, registryauth.PolicyConfigMapName))))
	// The racer DaemonSet supplies the agent placement in Racer mode. The
	// retired gantry-acr-auth DaemonSet is no longer watched: the operator
	// publishes the registry-auth policy for the node agents and reads their
	// results from Node labels instead of installing a per-node DaemonSet.
	b.Watches(&appsv1.DaemonSet{}, env.RequestSingleton(),
		builder.WithPredicates(env.ManagedWorkloadPredicate(env.InNamespaceNamed(daemonSetName, legacyNodeConfigDaemonSetName, overlayBDConfigDaemonSetName, workload.DataplaneDaemonSetName))))
	// A Linux AKS Flex node joining or leaving, or reporting a new registry-auth
	// state, re-reads the fleet's readiness. The watch is metadata-only and maps
	// to the singleton request, so it neither caches full Nodes nor fans out per
	// node, and reported states are coalesced into one pass.
	b.WatchesMetadata(&corev1.Node{}, registryAuthNodeHandler(registryAuthStatusCoalesce),
		builder.WithPredicates(registryAuthNodePredicate()))
	b.Watches(&coordinationv1.Lease{}, env.RequestSingleton(),
		builder.WithPredicates(chairLeaseDeletePredicate(env.Namespace)))
	b.Watches(&racerv1.ClusterCache{}, env.RequestSingleton(), builder.WithPredicates(racerCachePredicate()))
	b.Watches(&schedulingv1.PriorityClass{}, env.RequestSingleton(),
		builder.WithPredicates(predicate.NewPredicateFuncs(func(obj client.Object) bool {
			return obj.GetName() == priorityClassName
		})))
}

func detectInstallationManager(ctx context.Context, env *component.Env) (string, error) {
	priorityClass := &schedulingv1.PriorityClass{}
	if err := env.Client.Get(ctx, client.ObjectKey{Name: priorityClassName}, priorityClass); err != nil {
		if apierrors.IsNotFound(err) {
			return "", nil
		}

		return "", fmt.Errorf("get PriorityClass/%s installation owner: %w", priorityClassName, err)
	}

	if manager := priorityClass.Annotations[installationManagerAnnotation]; manager != "" {
		return manager, nil
	}

	if strings.EqualFold(priorityClass.Labels["app.kubernetes.io/managed-by"], "Helm") ||
		priorityClass.Annotations["meta.helm.sh/release-name"] != "" {
		return installationManagerHelm, nil
	}

	for _, fields := range priorityClass.ManagedFields {
		switch fields.Manager {
		case component.FieldOwner:
			return installationManagerOperator, nil
		case "helm":
			return installationManagerHelm, nil
		}
	}

	return "unknown", nil
}

func chairLeaseDeletePredicate(namespace string) predicate.Predicate {
	match := func(obj client.Object) bool {
		if obj.GetNamespace() != namespace || !strings.HasPrefix(obj.GetName(), "gantry-chair-") {
			return false
		}

		suffix := strings.TrimPrefix(obj.GetName(), "gantry-chair-")
		index, err := strconv.Atoi(suffix)

		return err == nil && len(suffix) == 2 && index >= 0 && index < 64
	}

	return predicate.Funcs{
		CreateFunc:  func(event.CreateEvent) bool { return false },
		DeleteFunc:  func(ev event.DeleteEvent) bool { return match(ev.Object) },
		UpdateFunc:  func(event.UpdateEvent) bool { return false },
		GenericFunc: func(event.GenericEvent) bool { return false },
	}
}

// decodeManifests decodes only the Gantry resources shared with the operator.
// Standalone resources must be added to this allowlist deliberately.
func decodeManifests(env *component.Env, mutate func(*unstructured.Unstructured) error) ([]*unstructured.Unstructured, error) {
	files, err := component.YamlFiles(gantrymanifests.Manifests)
	if err != nil {
		return nil, err
	}

	operatorFiles := make([]string, 0, len(operatorManifestFiles))

	for _, file := range files {
		if _, ok := operatorManifestFiles[file]; !ok {
			continue
		}

		operatorFiles = append(operatorFiles, file)
	}

	return env.DecodeManifestFiles(gantrymanifests.Manifests, operatorFiles, mutate)
}

func resourcesExist(ctx context.Context, env *component.Env) (bool, error) {
	for _, resource := range []struct {
		name   string
		object client.Object
	}{
		{name: configName, object: &corev1.ConfigMap{}},
		{name: daemonSetName, object: &appsv1.DaemonSet{}},
	} {
		key := client.ObjectKey{Namespace: env.Namespace, Name: resource.name}
		if err := env.Client.Get(ctx, key, resource.object); err == nil {
			return true, nil
		} else if !apierrors.IsNotFound(err) {
			return false, fmt.Errorf("get retained gantry resource %s/%s: %w", key.Namespace, key.Name, err)
		}
	}

	return false, nil
}

func legacyCleanupOperations(componentName, namespace string) []component.Operation {
	return []component.Operation{
		component.DeleteOperation(&appsv1.DaemonSet{
			TypeMeta:   metav1.TypeMeta{APIVersion: "apps/v1", Kind: "DaemonSet"},
			ObjectMeta: metav1.ObjectMeta{Namespace: namespace, Name: legacyNodeConfigDaemonSetName},
		}, componentName, ""),
		component.DeleteOperation(&corev1.ConfigMap{
			TypeMeta:   metav1.TypeMeta{APIVersion: "v1", Kind: "ConfigMap"},
			ObjectMeta: metav1.ObjectMeta{Namespace: namespace, Name: legacyNodeConfigName},
		}, componentName, ""),
		// The agent no longer runs Pod/Node informers, so the cluster-scoped
		// Nodes grant is removed rather than left behind on upgraded clusters.
		component.DeleteOperation(&rbacv1.ClusterRoleBinding{
			TypeMeta:   metav1.TypeMeta{APIVersion: "rbac.authorization.k8s.io/v1", Kind: "ClusterRoleBinding"},
			ObjectMeta: metav1.ObjectMeta{Name: legacyAgentClusterRoleName},
		}, componentName, ""),
		component.DeleteOperation(&rbacv1.ClusterRole{
			TypeMeta:   metav1.TypeMeta{APIVersion: "rbac.authorization.k8s.io/v1", Kind: "ClusterRole"},
			ObjectMeta: metav1.ObjectMeta{Name: legacyAgentClusterRoleName},
		}, componentName, ""),
	}
}

// applyMutator skips CRDs and the separately reconciled gantry-config ConfigMap,
// stamps the operator-derived agent image onto the agent DaemonSet, and stamps
// the config payload hash on its pod template so a config change rolls the
// DaemonSet. Only the agent and its init container are re-imaged. A non-nil
// racerPlacement switches the agent to the Racer backend.
func applyMutator(agentImage, overlayBDConfigImage, configHash string, artifactStreaming artifactStreamingConfig, racerPlacement *workload.NodePlacement) func(*unstructured.Unstructured) error {
	return func(obj *unstructured.Unstructured) error {
		if artifactStreaming.Enabled && racerPlacement != nil {
			return fmt.Errorf("artifact streaming cannot be combined with the Racer backend")
		}

		if obj.GetKind() == component.CRDKind {
			obj.Object = nil

			return nil
		}

		if obj.GetKind() == "ConfigMap" && obj.GetName() == configName {
			obj.Object = nil

			return nil
		}

		if obj.GetKind() == "DaemonSet" && obj.GetName() == daemonSetName {
			for _, name := range []string{initContainerName, agentContainerName} {
				if err := component.SetNamedContainerImage(obj, name, agentImage); err != nil {
					return fmt.Errorf("set gantry %s image: %w", name, err)
				}
			}

			if artifactStreaming.Enabled {
				if err := applyArtifactStreamingMode(obj, artifactStreaming); err != nil {
					return fmt.Errorf("enable gantry artifact streaming: %w", err)
				}
			}

			if racerPlacement != nil {
				if err := applyRacerMode(obj, racerPlacement); err != nil {
					return fmt.Errorf("configure gantry Racer backend: %w", err)
				}
			}

			return stampConfigHash(obj, configHashAnnotation, configHash)
		}

		if obj.GetKind() == "DaemonSet" && obj.GetName() == overlayBDConfigDaemonSetName {
			if !artifactStreaming.Enabled {
				obj.Object = nil

				return nil
			}

			if err := component.SetNamedContainerImage(obj, overlayBDConfigContainerName, overlayBDConfigImage); err != nil {
				return fmt.Errorf("set gantry OverlayBD configurator image: %w", err)
			}

			if err := component.SetNamedContainerImage(obj, overlayBDSnapshotterContainerName, agentImage); err != nil {
				return fmt.Errorf("set gantry OverlayBD snapshotter image: %w", err)
			}

			selector := make(map[string]any, len(artifactStreaming.NodeSelector))
			for key, value := range artifactStreaming.NodeSelector {
				selector[key] = value
			}

			if err := unstructured.SetNestedMap(obj.Object, selector, "spec", "template", "spec", "nodeSelector"); err != nil {
				return fmt.Errorf("set gantry OverlayBD configurator nodeSelector: %w", err)
			}
		}

		return nil
	}
}

// applyArtifactStreamingMode puts the range listener in the same network
// namespace as the host snapshotter and any node-local upstream registry proxy.
// When managed ACR identity binding is active, it also projects a short-lived
// ServiceAccount token with the configured audience so cold canonical-origin
// range fallbacks can authenticate without persisting credentials.
func applyArtifactStreamingMode(obj *unstructured.Unstructured, cfg artifactStreamingConfig) error {
	if err := unstructured.SetNestedField(obj.Object, true, "spec", "template", "spec", "hostNetwork"); err != nil {
		return err
	}

	if err := unstructured.SetNestedField(obj.Object, "ClusterFirstWithHostNet", "spec", "template", "spec", "dnsPolicy"); err != nil {
		return err
	}

	envs := []struct{ name, value string }{
		{artifactStreamingEnabledEnv, "true"},
		{"GANTRY_MIRROR_LISTEN", "127.0.0.1:5000"},
		{"GANTRY_MIRROR_BIND_ALLOW_NON_LOOPBACK", "false"},
	}
	if cfg.IdentityTokenAudience != "" {
		envs = append(envs,
			struct{ name, value string }{nodeAuthPathEnv, nodeAuthConfigPath},
			struct{ name, value string }{nodeAuthTokenPathEnv, identityTokenFilePath},
		)
	}

	for _, env := range envs {
		if err := setNamedContainerEnv(obj, agentContainerName, env.name, env.value); err != nil {
			return err
		}
	}

	containers, _, err := unstructured.NestedSlice(obj.Object, "spec", "template", "spec", "containers")
	if err != nil {
		return err
	}

	for index, item := range containers {
		container, ok := item.(map[string]any)
		if !ok || container["name"] != agentContainerName {
			continue
		}

		ports, _, err := unstructured.NestedSlice(container, "ports")
		if err != nil {
			return err
		}

		for _, item := range ports {
			port, ok := item.(map[string]any)
			if ok && port["name"] == "mirror" {
				delete(port, "hostPort")
				delete(port, "hostIP")
			}
		}

		if ports != nil {
			container["ports"] = ports
		}

		if cfg.IdentityTokenAudience != "" {
			mounts, _, err := unstructured.NestedSlice(container, "volumeMounts")
			if err != nil {
				return err
			}

			desiredMount := map[string]any{
				"name":      identityTokenVolumeName,
				"mountPath": identityTokenMountPath,
				"readOnly":  true,
			}
			replaced := false

			for mountIndex, entry := range mounts {
				mount, ok := entry.(map[string]any)
				if ok && mount["name"] == identityTokenVolumeName {
					mounts[mountIndex] = desiredMount
					replaced = true

					break
				}
			}

			if !replaced {
				mounts = append(mounts, desiredMount)
			}

			container["volumeMounts"] = mounts
		}

		containers[index] = container
	}

	if err := unstructured.SetNestedSlice(obj.Object, containers, "spec", "template", "spec", "containers"); err != nil {
		return err
	}

	if cfg.IdentityTokenAudience == "" {
		return nil
	}

	volumes, _, err := unstructured.NestedSlice(obj.Object, "spec", "template", "spec", "volumes")
	if err != nil {
		return err
	}

	desiredVolume := map[string]any{
		"name": identityTokenVolumeName,
		"projected": map[string]any{
			"sources": []any{
				map[string]any{
					"serviceAccountToken": map[string]any{
						"audience":          cfg.IdentityTokenAudience,
						"expirationSeconds": identityTokenExpirationSeconds,
						"path":              identityTokenFileName,
					},
				},
			},
		},
	}
	replaced := false

	for volIndex, entry := range volumes {
		vol, ok := entry.(map[string]any)
		if ok && vol["name"] == identityTokenVolumeName {
			volumes[volIndex] = desiredVolume
			replaced = true

			break
		}
	}

	if !replaced {
		volumes = append(volumes, desiredVolume)
	}

	return unstructured.SetNestedSlice(obj.Object, volumes, "spec", "template", "spec", "volumes")
}

func setNamedContainerEnv(obj *unstructured.Unstructured, containerName, name, value string) error {
	containers, found, err := unstructured.NestedSlice(obj.Object, "spec", "template", "spec", "containers")
	if err != nil {
		return err
	}

	if !found {
		return fmt.Errorf("containers not found")
	}

	for index, item := range containers {
		container, ok := item.(map[string]any)
		if !ok || container["name"] != containerName {
			continue
		}

		env, _, err := unstructured.NestedSlice(container, "env")
		if err != nil {
			return err
		}

		for envIndex, entry := range env {
			variable, ok := entry.(map[string]any)
			if ok && variable["name"] == name {
				variable["value"] = value
				env[envIndex] = variable
				container["env"] = env
				containers[index] = container

				return unstructured.SetNestedSlice(obj.Object, containers, "spec", "template", "spec", "containers")
			}
		}

		container["env"] = append(env, map[string]any{"name": name, "value": value})
		containers[index] = container

		return unstructured.SetNestedSlice(obj.Object, containers, "spec", "template", "spec", "containers")
	}

	return fmt.Errorf("container %q not found", containerName)
}

// stampConfigHash sets a config-hash annotation on a workload's pod template so a
// config change rolls it.
func stampConfigHash(obj *unstructured.Unstructured, annotation, hash string) error {
	annotations, _, err := unstructured.NestedStringMap(obj.Object, "spec", "template", "metadata", "annotations")
	if err != nil {
		return fmt.Errorf("get %s pod template annotations: %w", obj.GetName(), err)
	}

	if annotations == nil {
		annotations = map[string]string{}
	}

	annotations[annotation] = hash
	if err := unstructured.SetNestedStringMap(obj.Object, annotations, "spec", "template", "metadata", "annotations"); err != nil {
		return fmt.Errorf("set %s config hash annotation: %w", obj.GetName(), err)
	}

	return nil
}

// planConfig hashes the gantry config payload and, when no config exists,
// returns the operation that creates the embedded default. An existing
// operator or user-managed payload is never overwritten, so the returned
// operation is create-if-absent.
//
// See net.planConfig for why the hash is computed at plan time and what happens
// if another writer wins the create.
func planConfig(ctx context.Context, env *component.Env) (string, *corev1.ConfigMap, *component.Operation, error) {
	key := client.ObjectKey{Namespace: env.Namespace, Name: configName}
	existing := &corev1.ConfigMap{}

	err := env.Client.Get(ctx, key, existing)
	if err == nil {
		return confighash.Sum(existing), existing, nil, nil
	}

	if !apierrors.IsNotFound(err) {
		return "", nil, nil, fmt.Errorf("get gantry config %s/%s: %w", key.Namespace, key.Name, err)
	}

	desired, err := env.DefaultConfigMap(gantrymanifests.Manifests, configName, "gantry")
	if err != nil {
		return "", nil, nil, err
	}

	return confighash.Sum(desired), desired, &component.Operation{
		Kind:      component.OpCreateIfAbsent,
		Object:    component.ToUnstructured(desired),
		Component: Component{}.Name(),
	}, nil
}
