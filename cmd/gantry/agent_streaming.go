// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"net/http"
	"net/url"
	"strings"

	"github.com/Azure/unbounded/cmd/gantry/internal/config"
	streamingapi "github.com/Azure/unbounded/cmd/gantry/internal/streaming"
)

func newCanonicalOriginResolver(registries []config.UpstreamRegistry) func(streamingapi.OriginURL) (streamingapi.OriginURL, bool) {
	endpoints := make(map[string]*url.URL, len(registries))
	for _, registry := range registries {
		endpoint, err := url.Parse(registry.Endpoint)
		if err != nil || !endpoint.IsAbs() || endpoint.Host == "" {
			continue
		}

		endpoints[strings.ToLower(registry.Name)] = endpoint
		if registry.NSAlias != "" {
			endpoints[strings.ToLower(registry.NSAlias)] = endpoint
		}
	}

	return func(origin streamingapi.OriginURL) (streamingapi.OriginURL, bool) {
		canonical, err := url.Parse(origin.Raw)
		if err != nil {
			return streamingapi.OriginURL{}, false
		}

		endpoint, ok := endpoints[strings.ToLower(canonical.Host)]
		if !ok {
			return streamingapi.OriginURL{}, false
		}

		target := *endpoint
		target.RawPath = strings.TrimRight(endpoint.EscapedPath(), "/") + canonical.EscapedPath()
		target.Path, _ = url.PathUnescape(target.RawPath) //nolint:errcheck // EscapedPath always returns a valid escaped path.

		return streamingapi.OriginURL{Raw: target.String(), Digest: origin.Digest}, true
	}
}

// routeNodeLocalHandlers dispatches /blobs/ before the mirror's ServeMux can
// clean repeated slashes in the embedded origin URL.
func routeNodeLocalHandlers(streamingHandler, mirrorHandler http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.RequestURI, streamingapi.HandlerPrefix) || r.URL.Path == streamingapi.ReadinessPath {
			streamingHandler.ServeHTTP(w, r)

			return
		}

		mirrorHandler.ServeHTTP(w, r)
	})
}
