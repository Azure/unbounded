// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racerobject

import (
	"strings"
	"testing"
)

func TestValidateBucket(t *testing.T) {
	for _, tc := range []struct {
		name   string
		bucket string
		ok     bool
	}{
		{name: "simple", bucket: "models", ok: true},
		{name: "dots", bucket: "data.v1", ok: true},
		{name: "underscore and dash", bucket: "a_b-c", ok: true},
		{name: "max length", bucket: strings.Repeat("b", 255), ok: true},
		{name: "dot", bucket: "."},
		{name: "dot dot", bucket: ".."},
		{name: "slash", bucket: "a/b"},
		{name: "space", bucket: "a b"},
		{name: "url", bucket: "https://account.blob.core.windows.net"},
		{name: "empty", bucket: ""},
		{name: "too long", bucket: strings.Repeat("b", 256)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := ValidateBucket(tc.bucket)
			if tc.ok && err != nil {
				t.Fatalf("rejected: %v", err)
			}

			if !tc.ok && err == nil {
				t.Fatal("accepted invalid bucket")
			}
		})
	}
}
