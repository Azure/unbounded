// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha3

import (
	"strings"
	"testing"
)

func TestSHA256Fingerprint(t *testing.T) {
	got := SHA256Fingerprint([]byte("test"))

	want := "9f:86:d0:81:88:4c:7d:65:9a:2f:ea:a0:c5:5a:d0:15:a3:bf:4f:1b:2b:0b:82:2c:d1:5d:6c:15:b0:f0:0a:08"
	if got != want {
		t.Fatalf("SHA256Fingerprint() = %q, want %q", got, want)
	}
}

func TestNormalizeCertFingerprint(t *testing.T) {
	canonical := "9f:86:d0:81:88:4c:7d:65:9a:2f:ea:a0:c5:5a:d0:15:a3:bf:4f:1b:2b:0b:82:2c:d1:5d:6c:15:b0:f0:0a:08"

	tests := []struct {
		name    string
		input   string
		want    string
		wantErr bool
	}{
		{name: "canonical", input: canonical, want: canonical},
		{name: "uppercase", input: strings.ToUpper(canonical), want: canonical},
		{name: "whitespace", input: "  " + canonical + "\n", want: canonical},
		{name: "no separators", input: strings.ReplaceAll(canonical, ":", ""), want: canonical},
		{name: "too short", input: "aa:bb", wantErr: true},
		{name: "not hex", input: strings.Repeat("zz:", 31) + "zz", wantErr: true},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got, err := NormalizeCertFingerprint(tt.input)
			if tt.wantErr {
				if err == nil {
					t.Fatalf("NormalizeCertFingerprint(%q) = %q, want error", tt.input, got)
				}

				return
			}

			if err != nil {
				t.Fatalf("NormalizeCertFingerprint(%q): %v", tt.input, err)
			}

			if got != tt.want {
				t.Fatalf("NormalizeCertFingerprint(%q) = %q, want %q", tt.input, got, tt.want)
			}
		})
	}
}
