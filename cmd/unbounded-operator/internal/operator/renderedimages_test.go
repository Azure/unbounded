// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operator

import (
	"fmt"
	"maps"
	"slices"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime"
	clientgoscheme "k8s.io/client-go/kubernetes/scheme"
	"k8s.io/utils/ptr"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	machinav1 "github.com/Azure/unbounded/api/machina/v1alpha3"
	racerv1 "github.com/Azure/unbounded/api/racer/v1alpha1"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/component"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/components/racer"
	"github.com/Azure/unbounded/cmd/unbounded-operator/internal/racer/injector"
)

const (
	inventoryRegistry = "inventory.invalid/operator"
	inventoryTag      = "image-coverage"
)

func TestRenderedImageRepositories(t *testing.T) {
	tests := []struct {
		name       string
		path       []string
		containers []string
		init       []string
		want       []string
	}{
		{
			name: "deployment containers and init containers",
			path: []string{"spec", "template", "spec"},
			containers: []string{
				inventoryRegistry + "/controller:" + inventoryTag,
				inventoryRegistry + "/controller:" + inventoryTag,
			},
			init: []string{
				inventoryRegistry + "/bootstrap:" + inventoryTag,
				"mcr.microsoft.com/cbl-mariner/busybox:2.0",
			},
			want: []string{"bootstrap", "controller"},
		},
		{
			name: "injected pod init container",
			path: []string{"spec"},
			init: []string{inventoryRegistry + "/sidecar:" + inventoryTag},
			want: []string{"sidecar"},
		},
		{
			name:       "cronjob",
			path:       []string{"spec", "jobTemplate", "spec", "template", "spec"},
			containers: []string{inventoryRegistry + "/job:" + inventoryTag},
			want:       []string{"job"},
		},
		{
			name:       "third party only",
			path:       []string{"spec", "template", "spec"},
			containers: []string{"mcr.microsoft.com/cbl-mariner/busybox:2.0"},
			init:       []string{"inventory.invalid/operator-other/not-managed:" + inventoryTag},
			want:       nil,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			obj := &unstructured.Unstructured{Object: map[string]any{}}

			for field, images := range map[string][]string{"containers": tt.containers, "initContainers": tt.init} {
				var containers []any
				for _, image := range images {
					containers = append(containers, map[string]any{"image": image})
				}

				require.NoError(t, unstructured.SetNestedSlice(obj.Object, containers, append(slices.Clone(tt.path), field)...))
			}

			plan := component.NewPlan()
			plan.Add(component.Operation{Kind: component.OpApply, Object: obj})
			got, err := renderedImageRepositories(plan)
			require.NoError(t, err)
			require.Equal(t, tt.want, got)
		})
	}
}

func TestRenderedImageInventoryRejectsMissingImages(t *testing.T) {
	for _, tt := range []struct {
		name string
		got  []string
		want []string
	}{
		{name: "disabled or empty render", want: []string{"controller"}},
		{name: "additional image", got: []string{"controller", "new-image"}, want: []string{"controller"}},
		{name: "renamed image", got: []string{"renamed"}, want: []string{"controller"}},
		{name: "missing rendered image", got: []string{"controller"}, want: []string{"controller", "node"}},
	} {
		t.Run(tt.name, func(t *testing.T) {
			require.Error(t, compareRenderedImages(tt.got, tt.want))
		})
	}

	require.NoError(t, compareRenderedImages([]string{"node", "controller"}, []string{"controller", "node"}))
}

func TestRenderedImageRepositoriesSkipsCleanupAndRejectsWrongTags(t *testing.T) {
	obj := component.ToUnstructured(&corev1.Pod{
		Spec: corev1.PodSpec{Containers: []corev1.Container{{
			Name: "controller", Image: inventoryRegistry + "/controller:wrong-tag",
		}}},
	})
	plan := component.NewPlan()
	plan.Add(component.Operation{Kind: component.OpApply, Object: obj})
	_, err := renderedImageRepositories(plan)
	require.ErrorContains(t, err, "invalid sentinel image")

	for _, kind := range []component.OpKind{component.OpDelete, component.OpRun} {
		plan.Operations[0].Kind = kind
		images, err := renderedImageRepositories(plan)
		require.NoError(t, err)
		require.Empty(t, images, "%s does not write a workload", kind)
	}
}

func renderedImageRepositories(plan *component.Plan) ([]string, error) {
	seen := map[string]struct{}{}

	if plan == nil {
		return nil, nil
	}

	for _, op := range plan.Operations {
		if op.Kind == component.OpDelete || op.Kind == component.OpRun {
			continue
		}

		for _, path := range [][]string{
			{"spec"},
			{"spec", "template", "spec"},
			{"spec", "jobTemplate", "spec", "template", "spec"},
		} {
			for _, field := range []string{"containers", "initContainers"} {
				containers, _, err := unstructured.NestedSlice(op.Object.Object, append(slices.Clone(path), field)...)
				if err != nil {
					return nil, err
				}

				for _, value := range containers {
					container, ok := value.(map[string]any)
					if !ok {
						return nil, fmt.Errorf("%s contains a non-object container", field)
					}

					image, _, err := unstructured.NestedString(container, "image")
					if err != nil {
						return nil, err
					}

					repository, managed := strings.CutPrefix(image, inventoryRegistry+"/")
					if !managed {
						continue
					}

					repository, tagged := strings.CutSuffix(repository, ":"+inventoryTag)
					if !tagged || repository == "" || strings.ContainsAny(repository, ":@") {
						return nil, fmt.Errorf("invalid sentinel image %q", image)
					}

					seen[repository] = struct{}{}
				}
			}
		}
	}

	return slices.Sorted(maps.Keys(seen)), nil
}

func compareRenderedImages(got, want []string) error {
	if len(got) == 0 || len(want) == 0 {
		return fmt.Errorf("required component has no rendered or expected images: rendered=%v expected=%v", got, want)
	}

	got, want = slices.Clone(got), slices.Clone(want)
	slices.Sort(got)
	slices.Sort(want)

	if !slices.Equal(got, want) {
		return fmt.Errorf("rendered image repositories %v differ from componentImages %v", got, want)
	}

	return nil
}

func TestComponentImagesMatchRenderedWorkloads(t *testing.T) {
	renderedComponentImages(t)
}

// renderedComponentImages verifies the explicit inventory before pipeline
// checks consume it. Each enabled scenario must render images on its own.
func renderedComponentImages(t *testing.T) map[string][]string {
	t.Helper()

	registry := DefaultRegistry()
	require.NoError(t, registry.Validate())

	inventory := map[string][]string{}

	for _, streaming := range []bool{false, true} {
		t.Run(fmt.Sprintf("artifact-streaming=%t", streaming), func(t *testing.T) {
			site := machinav1.Site{ObjectMeta: metav1.ObjectMeta{Name: "image-coverage"}}
			site.Spec.Components.Metalman = &machinav1.MetalmanComponentSpec{
				SiteComponentSpec: machinav1.SiteComponentSpec{Enabled: ptr.To(true)},
			}
			site.Spec.Components.CenterPivot = &machinav1.CenterPivotComponentSpec{
				SiteComponentSpec: machinav1.SiteComponentSpec{Enabled: ptr.To(true)},
				NebraskaURL:       "https://nebraska.example.com/v1/update",
				Apps:              []machinav1.CenterPivotApp{{Name: "acl", AppID: "11111111-2222-3333-4444-555555555555"}},
			}
			site.Spec.Components.Gantry = &machinav1.GantryComponentSpec{
				ArtifactStreaming: &machinav1.GantryArtifactStreamingSpec{
					Enabled:      streaming,
					NodeSelector: map[string]string{"kubernetes.azure.com/agentpool": "streaming"},
				},
			}

			record := func(t *testing.T, name string, plan *component.Plan) {
				t.Helper()

				images, err := renderedImageRepositories(plan)
				require.NoError(t, err)

				if _, imageless := imagelessComponents[name]; imageless {
					require.Empty(t, images, "%s is declared imageless", name)
					return
				}

				require.NotEmpty(t, images, "%s rendered no operator-managed workload images", name)
				inventory[name] = append(inventory[name], images...)
			}

			for _, c := range registry.Cluster {
				t.Run(c.Name(), func(t *testing.T) {
					env := imageCoverageEnv(t, c.Name())
					plan, result, err := c.Plan(t.Context(), env, []machinav1.Site{site})
					require.NoError(t, err)
					require.NoError(t, result.Err)
					record(t, c.Name(), plan)

					if c.Name() == "racer" {
						// racer-object is rendered by admission, not Plan.
						pod := &corev1.Pod{
							ObjectMeta: metav1.ObjectMeta{
								Labels:      map[string]string{injector.EnabledLabel: injector.EnabledValue},
								Annotations: map[string]string{injector.CacheAnnotation: "image-coverage"},
							},
							Spec: corev1.PodSpec{Containers: []corev1.Container{{Name: "app", Image: "example.com/app:v1"}}},
						}
						require.NoError(t, injector.Mutate(t.Context(), pod, racer.ObjectImage(env.Config), injector.APILookups(env.Client)))

						injected := component.NewPlan()
						injected.Add(component.Operation{Kind: component.OpApply, Object: component.ToUnstructured(pod)})
						record(t, c.Name(), injected)
					}
				})
			}

			for _, c := range registry.Site {
				t.Run(c.Name(), func(t *testing.T) {
					require.True(t, c.Enabled(&site), "image coverage fixture must enable %s", c.Name())
					plan, result, err := c.Plan(t.Context(), imageCoverageEnv(t, c.Name()), &site)
					require.NoError(t, err)
					require.NoError(t, result.Err)
					record(t, c.Name(), plan)
				})
			}
		})
	}

	for name, images := range inventory {
		slices.Sort(images)
		inventory[name] = slices.Compact(images)
		require.NoError(t, compareRenderedImages(inventory[name], componentImages[name]), "component %s", name)
	}

	for name := range componentImages {
		require.Contains(t, inventory, name, "expected component was not rendered")
	}

	return inventory
}

func imageCoverageEnv(t *testing.T, name string) *component.Env {
	t.Helper()

	scheme := runtime.NewScheme()
	require.NoError(t, clientgoscheme.AddToScheme(scheme))
	require.NoError(t, machinav1.AddToScheme(scheme))
	require.NoError(t, racerv1.AddToScheme(scheme))

	var objects []client.Object
	if name == "racer" {
		// A cache requests installation; the existing managed identity lets
		// planning reach the dataplane without executing bootstrap operations.
		objects = append(objects,
			&racerv1.ClusterCache{ObjectMeta: metav1.ObjectMeta{Name: "image-coverage"}},
			&corev1.Secret{ObjectMeta: metav1.ObjectMeta{
				Name:      "racer-state",
				Namespace: component.DefaultNamespace,
				UID:       "image-coverage-state",
				Labels:    map[string]string{"unbounded-cloud.io/racer-manager": component.FieldOwner},
			}},
		)
	}

	return &component.Env{
		Client:    fake.NewClientBuilder().WithScheme(scheme).WithObjects(objects...).Build(),
		Scheme:    scheme,
		Namespace: component.DefaultNamespace,
		Config:    component.Config{ImageRegistry: inventoryRegistry, ImageTag: inventoryTag},
	}
}
