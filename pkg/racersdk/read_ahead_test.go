// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package racersdk

import "testing"

func TestClientReadAheadPages(t *testing.T) {
	for name, tc := range map[string]struct {
		in   int
		want int
		ok   bool
	}{
		"default": {0, 0, true},
		"one":     {1, 1, true},
		"max":     {64, 64, true},
		"over":    {65, 0, false},
		"neg":     {-1, 0, false},
	} {
		t.Run(name, func(t *testing.T) {
			c, err := newClient(ClientConfig{Cache: "blobs", ReadAheadPages: tc.in}, "/nonexistent/socket")
			if !tc.ok {
				if err == nil {
					t.Fatal("expected an error")
				}

				return
			}

			if err != nil {
				t.Fatal(err)
			}

			defer c.Close()

			if c.readAhead != tc.want {
				t.Fatalf("readAhead = %d, want %d", c.readAhead, tc.want)
			}
		})
	}
}
