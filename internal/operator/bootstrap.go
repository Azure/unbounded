// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package operator

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"time"

	"github.com/go-logr/logr"
	apiextensionsv1 "k8s.io/apiextensions-apiserver/pkg/apis/apiextensions/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/util/wait"
	utilyaml "k8s.io/apimachinery/pkg/util/yaml"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/log"

	racercrd "github.com/Azure/unbounded/api/racer/v1alpha1/crd"
	machinamanifests "github.com/Azure/unbounded/deploy/machina"
	netmanifests "github.com/Azure/unbounded/deploy/net"
	"github.com/Azure/unbounded/internal/operator/component"
)

const (
	// crdEstablishedPoll is the poll interval while waiting for CRDs to become
	// Established.
	crdEstablishedPoll = time.Second

	// crdEstablishedTimeout preserves the full establishment window after the
	// apply phase while CRDBootstrapTimeout bounds the complete operation.
	crdEstablishedTimeout = 2 * time.Minute
)

// CRDBootstrapTimeout bounds the complete CRD bootstrap, including manifest
// applies and waiting for every CRD to be served by the apiserver. The operator
// health server only binds after bootstrap, so the startupProbe budget in
// deploy/unbounded-operator/chart/templates/04-deployment.yaml must exceed this timeout.
const CRDBootstrapTimeout = 4 * time.Minute

// RequiredCRDNames is the complete set of CRDs owned and bootstrapped by the
// unbounded-operator.
var RequiredCRDNames = [...]string{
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
}

// bootstrapManifestSets returns the embedded manifest filesystems whose CRDs the
// operator installs at startup. The operator owns CRD lifecycle so a cluster can
// be maintained by applying the operator manifests alone; the reconcile loop no
// longer applies CRDs.
func bootstrapManifestSets() []fs.FS {
	return []fs.FS{machinamanifests.Manifests, netmanifests.Manifests, racercrd.Manifests}
}

// BootstrapCRDs server-side applies every CustomResourceDefinition embedded in
// the machina, net, and Racer manifests and waits for each to become Established.
// It is idempotent and must run before the manager starts, because typed
// informers cannot sync until their CRDs are served.
func BootstrapCRDs(ctx context.Context, c client.Client) error {
	return bootstrapCRDs(ctx, c, CRDBootstrapTimeout)
}

func bootstrapCRDs(ctx context.Context, c client.Client, timeout time.Duration) error {
	bootstrapCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	ctx = bootstrapCtx
	logger := log.FromContext(ctx).WithName("crd-bootstrap")

	appliedCount := 0

	for _, manifests := range bootstrapManifestSets() {
		applied, err := applyCRDsFromFS(ctx, logger, c, manifests)
		if err != nil {
			return err
		}

		appliedCount += len(applied)
	}

	if appliedCount == 0 {
		return nil
	}

	if err := waitForCRDsEstablished(ctx, c, RequiredCRDNames[:]); err != nil {
		return err
	}

	logger.Info("CRDs installed and established", "count", appliedCount)

	return nil
}

// applyCRDsFromFS applies every CRD found in the given manifest filesystem and
// returns the names it applied.
func applyCRDsFromFS(ctx context.Context, logger logr.Logger, c client.Client, manifests fs.FS) ([]string, error) {
	files, err := component.YamlFiles(manifests)
	if err != nil {
		return nil, err
	}

	var names []string

	for _, file := range files {
		data, err := fs.ReadFile(manifests, file)
		if err != nil {
			return nil, fmt.Errorf("read manifest %s: %w", file, err)
		}

		decoder := utilyaml.NewYAMLOrJSONDecoder(bytes.NewReader(data), 4096)

		for {
			obj := &unstructured.Unstructured{}
			if err := decoder.Decode(obj); err != nil {
				if errors.Is(err, io.EOF) {
					break
				}

				return nil, fmt.Errorf("decode %s: %w", file, err)
			}

			if obj.Object == nil || obj.GetKind() != component.CRDKind {
				continue
			}

			name := obj.GetName()
			start := time.Now()

			applyCfg := client.ApplyConfigurationFromUnstructured(obj)
			if err := c.Apply(ctx, applyCfg, client.FieldOwner(FieldOwner), client.ForceOwnership); err != nil {
				CRDEnsureDuration.WithLabelValues(name).Observe(time.Since(start).Seconds())
				CRDEnsureErrors.WithLabelValues(name).Inc()

				return nil, fmt.Errorf("apply CRD %s: %w", name, err)
			}

			CRDEnsureDuration.WithLabelValues(name).Observe(time.Since(start).Seconds())

			logger.Info("applied CRD", "name", name)
			names = append(names, name)
		}
	}

	return names, nil
}

// waitForCRDsEstablished blocks until every named CRD reports the Established
// condition or its context ends.
func waitForCRDsEstablished(ctx context.Context, c client.Client, names []string) error {
	waitCtx, cancel := context.WithTimeout(ctx, crdEstablishedTimeout)
	defer cancel()

	return wait.PollUntilContextCancel(waitCtx, crdEstablishedPoll, true, func(ctx context.Context) (bool, error) {
		for _, name := range names {
			crd := &apiextensionsv1.CustomResourceDefinition{}
			if err := c.Get(ctx, client.ObjectKey{Name: name}, crd); err != nil {
				if apierrors.IsNotFound(err) {
					return false, nil
				}

				return false, err
			}

			if crd.DeletionTimestamp != nil {
				return false, fmt.Errorf("customresourcedefinition %s is being deleted", name)
			}

			if !crdEstablished(crd) {
				return false, nil
			}
		}

		return true, nil
	})
}

// crdEstablished reports whether a CRD has the Established=True condition.
func crdEstablished(crd *apiextensionsv1.CustomResourceDefinition) bool {
	if crd.DeletionTimestamp != nil {
		return false
	}

	for _, cond := range crd.Status.Conditions {
		if cond.Type == apiextensionsv1.Established && cond.Status == apiextensionsv1.ConditionTrue {
			return true
		}
	}

	return false
}
