// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package nettest runs parts of net in process for other components' tests.
// The rest of net is private to cmd/net.
package nettest

import (
	"context"
	"fmt"

	"k8s.io/client-go/dynamic"
	"k8s.io/client-go/dynamic/dynamicinformer"
	"k8s.io/client-go/informers"
	"k8s.io/client-go/kubernetes"
	"k8s.io/client-go/rest"

	"github.com/Azure/unbounded/cmd/net/internal/controller"
)

// WireGuardPubKeyAnnotation is the Node annotation that holds a node's
// WireGuard public key.
const WireGuardPubKeyAnnotation = controller.WireGuardPubKeyAnnotation

// StartSiteController runs net's real SiteController against the API server in
// config, with one worker, until ctx is done. It starts the informers the
// controller needs. The returned channel receives the controller's result.
func StartSiteController(ctx context.Context, config *rest.Config) (<-chan error, error) {
	clientset, err := kubernetes.NewForConfig(config)
	if err != nil {
		return nil, fmt.Errorf("build typed client: %w", err)
	}

	dynamicClient, err := dynamic.NewForConfig(config)
	if err != nil {
		return nil, fmt.Errorf("build dynamic client: %w", err)
	}

	dynamicInformerFactory := dynamicinformer.NewDynamicSharedInformerFactory(dynamicClient, 0)
	typedInformerFactory := informers.NewSharedInformerFactory(clientset, 0)

	siteController, err := controller.NewSiteController(clientset, dynamicClient, dynamicInformerFactory, typedInformerFactory)
	if err != nil {
		return nil, fmt.Errorf("build SiteController: %w", err)
	}

	dynamicInformerFactory.Start(ctx.Done())
	typedInformerFactory.Start(ctx.Done())

	result := make(chan error, 1)

	go func() {
		result <- siteController.Run(ctx, 1)
	}()

	return result, nil
}
