// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	// reference.Parse accepts only digests whose hash is linked into the binary.
	_ "crypto/sha256"
	"fmt"

	"github.com/distribution/reference"
)

// imageReference is a container image reference split into its parts.
type imageReference struct {
	// name is the registry and repository, such as registry.k8s.io/kube-proxy.
	name string

	// tag is empty when the reference names none.
	tag string

	// digest is empty when the reference names none.
	digest string
}

// hasVersion reports whether the reference pins a tag or a digest.
func (r imageReference) hasVersion() bool {
	return r.tag != "" || r.digest != ""
}

// parseImageReference splits an image reference into its name, tag and digest
// with reference.Parse, the parser the operator validates the image with.
//
// It does not normalize the name, so kube-proxy stays kube-proxy instead of
// becoming docker.io/library/kube-proxy. A colon starts a tag only after the
// last slash, so the port in localhost:5000/kube-proxy belongs to the name and
// the reference has no version.
func parseImageReference(image string) (imageReference, error) {
	ref, err := reference.Parse(image)
	if err != nil {
		return imageReference{}, fmt.Errorf("image reference %q: %w", image, err)
	}

	var parsed imageReference

	if named, ok := ref.(reference.Named); ok {
		parsed.name = named.Name()
	}

	if tagged, ok := ref.(reference.Tagged); ok {
		parsed.tag = tagged.Tag()
	}

	if digested, ok := ref.(reference.Digested); ok {
		parsed.digest = digested.Digest().String()
	}

	return parsed, nil
}
