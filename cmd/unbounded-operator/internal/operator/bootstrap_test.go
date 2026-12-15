// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operator

import (
	"context"
	"errors"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus/testutil"
	apiextensionsv1 "k8s.io/apiextensions-apiserver/pkg/apis/apiextensions/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
	"sigs.k8s.io/controller-runtime/pkg/client/interceptor"
	ctrlmetrics "sigs.k8s.io/controller-runtime/pkg/metrics"

	"github.com/Azure/unbounded/cmd/unbounded-operator/crds"
)

func TestBootstrapCRDsTimeoutCancelsBlockedApply(t *testing.T) {
	applyStarted := make(chan struct{})

	var (
		name   string
		before float64
	)

	cli := fake.NewClientBuilder().
		WithInterceptorFuncs(interceptor.Funcs{
			Apply: func(ctx context.Context, _ client.WithWatch, obj runtime.ApplyConfiguration, _ ...client.ApplyOption) error {
				named, ok := obj.(interface{ GetName() string })
				if !ok {
					t.Fatal("CRD apply configuration does not expose a name")
				}

				name = named.GetName()
				before = testutil.ToFloat64(CRDEnsureErrors.WithLabelValues(name))

				close(applyStarted)
				<-ctx.Done()

				return ctx.Err()
			},
		}).
		Build()

	err := bootstrapCRDs(context.Background(), cli, 20*time.Millisecond)
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("bootstrapCRDs error = %v, want context deadline exceeded", err)
	}

	if got := testutil.ToFloat64(CRDEnsureErrors.WithLabelValues(name)); got != before+1 {
		t.Fatalf("CRD ensure errors = %v, want %v", got, before+1)
	}

	select {
	case <-applyStarted:
	default:
		t.Fatal("BootstrapCRDs did not attempt an apply")
	}
}

// TestBootstrapCRDsAppliesEmbeddedCRDs exercises the real startup CRD bootstrap
// against the embedded machina, net, and Racer manifests. A fake
// client records the applied CRDs and reports them Established so the wait
// completes. It guards that the operator installs every required CRD
// itself, which is what lets a cluster be maintained by applying the operator
// manifests alone.
func TestBootstrapCRDsAppliesEmbeddedCRDs(t *testing.T) {
	scheme := runtime.NewScheme()
	if err := apiextensionsv1.AddToScheme(scheme); err != nil {
		t.Fatalf("add apiextensions: %v", err)
	}

	applied := map[string]bool{}

	cli := fake.NewClientBuilder().
		WithScheme(scheme).
		WithInterceptorFuncs(interceptor.Funcs{
			Apply: func(_ context.Context, _ client.WithWatch, obj runtime.ApplyConfiguration, _ ...client.ApplyOption) error {
				if named, ok := obj.(interface{ GetName() string }); ok {
					applied[named.GetName()] = true
				}

				return nil
			},
			// Report every CRD Established so waitForCRDsEstablished returns
			// promptly.
			Get: func(_ context.Context, _ client.WithWatch, key client.ObjectKey, obj client.Object, _ ...client.GetOption) error {
				crd, ok := obj.(*apiextensionsv1.CustomResourceDefinition)
				if !ok {
					return apierrorsNotImplemented(key)
				}

				crd.Name = key.Name
				crd.Status.Conditions = []apiextensionsv1.CustomResourceDefinitionCondition{{
					Type:   apiextensionsv1.Established,
					Status: apiextensionsv1.ConditionTrue,
				}}

				return nil
			},
		}).
		Build()

	if err := BootstrapCRDs(context.Background(), cli); err != nil {
		t.Fatalf("BootstrapCRDs: %v", err)
	}

	for _, name := range crds.Names {
		if !applied[name] {
			t.Fatalf("expected CRD %q to be installed by BootstrapCRDs (applied=%v)", name, applied)
		}
	}

	if len(applied) != len(crds.Names) {
		t.Fatalf("BootstrapCRDs applied %d CRDs, want %d (applied=%v)", len(applied), len(crds.Names), applied)
	}

	if count := testutil.CollectAndCount(CRDEnsureDuration); count != len(crds.Names) {
		t.Fatalf("CRD duration metric has %d series, want %d", count, len(crds.Names))
	}

	metricFamilies, err := ctrlmetrics.Registry.Gather()
	if err != nil {
		t.Fatalf("gather controller-runtime metrics: %v", err)
	}

	observed := map[string]bool{}

	for _, family := range metricFamilies {
		if family.GetName() != "unbounded_cni_controller_crd_ensure_duration_seconds" {
			continue
		}

		for _, metric := range family.Metric {
			for _, label := range metric.Label {
				if label.GetName() == "crd" {
					observed[label.GetValue()] = metric.Histogram.GetSampleCount() > 0
				}
			}
		}
	}

	for _, name := range crds.Names {
		if !observed[name] {
			t.Fatalf("CRD duration metric for %s has no observations", name)
		}
	}

	wantFamilies := map[string]bool{
		"unbounded_cni_controller_crd_ensure_duration_seconds": false,
		"unbounded_cni_controller_crd_ensure_errors_total":     false,
	}
	for _, family := range metricFamilies {
		if _, ok := wantFamilies[family.GetName()]; ok {
			wantFamilies[family.GetName()] = len(family.Metric) > 0
		}
	}

	for family, present := range wantFamilies {
		if !present {
			t.Fatalf("controller-runtime registry did not expose %s", family)
		}
	}
}

// TestBootstrapCRDsWaitsForEstablished proves BootstrapCRDs blocks on the
// Established condition rather than returning as soon as a CRD exists.
func TestBootstrapCRDsWaitsForEstablished(t *testing.T) {
	scheme := runtime.NewScheme()
	if err := apiextensionsv1.AddToScheme(scheme); err != nil {
		t.Fatalf("add apiextensions: %v", err)
	}

	var (
		mu        sync.Mutex
		gets      int
		firstSeen bool
	)

	cli := fake.NewClientBuilder().
		WithScheme(scheme).
		WithInterceptorFuncs(interceptor.Funcs{
			Apply: func(context.Context, client.WithWatch, runtime.ApplyConfiguration, ...client.ApplyOption) error {
				return nil
			},
			Get: func(_ context.Context, _ client.WithWatch, key client.ObjectKey, obj client.Object, _ ...client.GetOption) error {
				crd, ok := obj.(*apiextensionsv1.CustomResourceDefinition)
				if !ok {
					return apierrorsNotImplemented(key)
				}

				crd.Name = key.Name

				mu.Lock()
				gets++
				established := firstSeen
				firstSeen = true
				mu.Unlock()

				if established {
					crd.Status.Conditions = []apiextensionsv1.CustomResourceDefinitionCondition{{
						Type:   apiextensionsv1.Established,
						Status: apiextensionsv1.ConditionTrue,
					}}
				}

				return nil
			},
		}).
		Build()

	if err := BootstrapCRDs(context.Background(), cli); err != nil {
		t.Fatalf("BootstrapCRDs: %v", err)
	}

	mu.Lock()
	defer mu.Unlock()

	// A single pass (one Get) would mean it never waited for establishment.
	if gets <= len(crds.Names) {
		t.Fatalf("expected BootstrapCRDs to re-poll for establishment; got %d Gets for %d CRDs", gets, len(crds.Names))
	}
}

func TestWaitForCRDsEstablishedRejectsDeletingCRDImmediately(t *testing.T) {
	now := metav1.Now()
	cli := fake.NewClientBuilder().
		WithInterceptorFuncs(interceptor.Funcs{
			Get: func(_ context.Context, _ client.WithWatch, key client.ObjectKey, obj client.Object, _ ...client.GetOption) error {
				crd := obj.(*apiextensionsv1.CustomResourceDefinition)
				crd.Name = key.Name
				crd.DeletionTimestamp = &now
				crd.Status.Conditions = []apiextensionsv1.CustomResourceDefinitionCondition{{
					Type:   apiextensionsv1.Established,
					Status: apiextensionsv1.ConditionTrue,
				}}

				return nil
			},
		}).
		Build()

	started := time.Now()

	err := waitForCRDsEstablished(context.Background(), cli, []string{"deleting.example.com"})
	if err == nil || !strings.Contains(err.Error(), "deleting.example.com is being deleted") {
		t.Fatalf("waitForCRDsEstablished error = %v, want deleting CRD error", err)
	}

	if elapsed := time.Since(started); elapsed >= crdEstablishedPoll {
		t.Fatalf("waitForCRDsEstablished polled for %v instead of failing immediately", elapsed)
	}
}

func TestCRDEstablishedRejectsDeletingCRD(t *testing.T) {
	crd := &apiextensionsv1.CustomResourceDefinition{
		Status: apiextensionsv1.CustomResourceDefinitionStatus{
			Conditions: []apiextensionsv1.CustomResourceDefinitionCondition{{
				Type:   apiextensionsv1.Established,
				Status: apiextensionsv1.ConditionTrue,
			}},
		},
	}
	if !crdEstablished(crd) {
		t.Fatal("live Established CRD was rejected")
	}

	now := metav1.Now()

	crd.DeletionTimestamp = &now
	if crdEstablished(crd) {
		t.Fatal("terminating CRD was treated as established")
	}
}

func TestRequiredCRDNames(t *testing.T) {
	want := [...]string{
		"machines.unbounded-cloud.io",
		"machineoperations.unbounded-cloud.io",
		"sites.unbounded-cloud.io",
		"machineconfigurations.unbounded-cloud.io",
		"machineoperationcredentials.unbounded-cloud.io",
		"machineconfigurationversions.unbounded-cloud.io",
		"machineclasses.unbounded-cloud.io",
		"machineallocations.unbounded-cloud.io",
		"sitenodeslices.net.unbounded-cloud.io",
		"gatewaypools.net.unbounded-cloud.io",
		"gatewaypoolnodes.net.unbounded-cloud.io",
		"sitegatewaypoolassignments.net.unbounded-cloud.io",
		"sitepeerings.net.unbounded-cloud.io",
		"gatewaypoolpeerings.net.unbounded-cloud.io",
		"clustercaches.racer.unbounded-cloud.io",
		"clustercacheprefills.racer.unbounded-cloud.io",
	}

	if crds.Names != want {
		t.Fatalf("crds.Names = %v, want %v", crds.Names, want)
	}
}

// apierrorsNotImplemented is a small helper so a non-CRD Get in the test fails
// loudly rather than silently.
func apierrorsNotImplemented(key client.ObjectKey) error {
	return &notImplementedError{key: key}
}

type notImplementedError struct{ key client.ObjectKey }

func (e *notImplementedError) Error() string {
	return "unexpected Get for non-CRD object: " + e.key.String()
}
