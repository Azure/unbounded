// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package v1alpha3

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"strings"
)

// SHA256Fingerprint returns the lowercase, colon-separated SHA-256
// fingerprint of data. It is the canonical form for Redfish certificate
// fingerprints and TPM endorsement key fingerprints.
func SHA256Fingerprint(data []byte) string {
	sum := sha256.Sum256(data)
	encoded := hex.EncodeToString(sum[:])

	var b strings.Builder

	b.Grow(len(encoded) + sha256.Size - 1)

	for i := 0; i < len(encoded); i += 2 {
		if i > 0 {
			b.WriteByte(':')
		}

		b.WriteString(encoded[i : i+2])
	}

	return b.String()
}

// NormalizeCertFingerprint converts a SHA-256 fingerprint written as hex
// bytes separated by colons to the canonical lowercase form. It accepts
// uppercase input and surrounding whitespace.
func NormalizeCertFingerprint(fingerprint string) (string, error) {
	compact := strings.ToLower(strings.ReplaceAll(strings.TrimSpace(fingerprint), ":", ""))
	if len(compact) != sha256.Size*2 {
		return "", fmt.Errorf("certificate fingerprint must be a SHA-256 fingerprint of 32 hex bytes")
	}

	if _, err := hex.DecodeString(compact); err != nil {
		return "", fmt.Errorf("certificate fingerprint must contain only hex bytes: %w", err)
	}

	var b strings.Builder

	b.Grow(len(compact) + sha256.Size - 1)

	for i := 0; i < len(compact); i += 2 {
		if i > 0 {
			b.WriteByte(':')
		}

		b.WriteString(compact[i : i+2])
	}

	return b.String(), nil
}
