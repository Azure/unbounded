// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package nettest

import (
	"testing"

	"k8s.io/client-go/rest"
)

func TestStartSiteControllerRejectsBadConfig(t *testing.T) {
	result, err := StartSiteController(t.Context(), &rest.Config{Host: "http://[::1"})
	if err == nil {
		t.Fatal("StartSiteController accepted a host that is not a URL")
	}

	if result != nil {
		t.Fatal("StartSiteController returned a result channel with an error")
	}
}
