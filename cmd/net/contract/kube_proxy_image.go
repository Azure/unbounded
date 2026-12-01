// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package contract holds what net shares with other components: the flag the
// operator uses to pass the managed kube-proxy image to net's controller.
package contract

// ManagedKubeProxyImageFlag is the controller flag that sets the image of the
// managed kube-proxy DaemonSets. The operator passes it on the controller's
// behalf, so the name is shared rather than written out on both sides.
const ManagedKubeProxyImageFlag = "managed-kube-proxy-image"
