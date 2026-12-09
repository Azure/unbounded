// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package racerobject validates the bucket names used by Racer object
// identities. The canonical schema-1 identity encoding is defined by the Rust
// racer-object sidecar and is not duplicated here.
package racerobject

import "errors"

func validBucket(value string) bool {
	if value == "" || len(value) > 255 || value == "." || value == ".." {
		return false
	}

	// Include legacy S3-compatible bucket names, but not paths or endpoint URLs.
	for _, c := range value {
		if (c < 'a' || c > 'z') && (c < 'A' || c > 'Z') && (c < '0' || c > '9') && c != '.' && c != '-' && c != '_' {
			return false
		}
	}

	return true
}

var errInvalidBucket = errors.New("invalid bucket")

// ValidateBucket reports whether an origin accepts bucket, so callers that
// render origin flags can reject it before the origin starts.
func ValidateBucket(bucket string) error {
	if !validBucket(bucket) {
		return errInvalidBucket
	}

	return nil
}
