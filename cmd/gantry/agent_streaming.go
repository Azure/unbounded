// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"fmt"
	"net/http"
	"net/url"
	"os"
	"strings"

	"sigs.k8s.io/yaml"

	"github.com/Azure/unbounded/cmd/gantry/internal/config"
	streamingapi "github.com/Azure/unbounded/cmd/gantry/internal/streaming"
	"github.com/Azure/unbounded/internal/registryauth"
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

		authority := strings.ToLower(canonical.Host)

		endpoint, ok := endpoints[authority]
		if !ok {
			return streamingapi.OriginURL{}, false
		}

		target := *endpoint
		target.RawPath = strings.TrimRight(endpoint.EscapedPath(), "/") + canonical.EscapedPath()
		target.Path, _ = url.PathUnescape(target.RawPath) //nolint:errcheck // EscapedPath always returns a valid escaped path.

		return streamingapi.OriginURL{
			Raw:               target.String(),
			Digest:            origin.Digest,
			CanonicalRegistry: authority,
		}, true
	}
}

func newStreamingCredentials(c *config.Config) (streamingapi.CredentialProvider, error) {
	static := make(map[string]streamingapi.StaticCredential)

	var fallbacks []streamingapi.CredentialProvider

	for _, ur := range c.UpstreamRegistries {
		if ur.AzureWorkloadIdentity {
			provider, err := streamingapi.NewWorkloadIdentityCredentials(ur.Name,
				os.Getenv("AZURE_CLIENT_ID"), os.Getenv("AZURE_TENANT_ID"),
				os.Getenv("AZURE_FEDERATED_TOKEN_FILE"), os.Getenv("AZURE_AUTHORITY_HOST"))
			if err != nil {
				return nil, fmt.Errorf("upstream registry %q: %w", ur.Name, err)
			}

			fallbacks = append(fallbacks, provider)
		}

		if ur.CredentialsPath == "" {
			continue
		}

		b, err := os.ReadFile(ur.CredentialsPath) //#nosec G304 -- operator-supplied path
		if err != nil {
			return nil, fmt.Errorf("streaming credentials %q: %w", ur.CredentialsPath, err)
		}

		line := strings.TrimSpace(string(b))

		idx := strings.IndexByte(line, ':')
		if idx <= 0 || idx == len(line)-1 {
			return nil, fmt.Errorf("streaming credentials %q: want \"username:password\"", ur.CredentialsPath)
		}

		cred := streamingapi.StaticCredential{Username: line[:idx], Password: line[idx+1:]}
		static[strings.ToLower(ur.Name)] = cred

		if ur.NSAlias != "" {
			static[strings.ToLower(ur.NSAlias)] = cred
		}
	}

	nodeAuthPath := strings.TrimSpace(c.NodeAuthPath)
	if nodeAuthPath != "" {
		raw, err := os.ReadFile(nodeAuthPath) //#nosec G304 -- operator-supplied path
		if err != nil {
			if !os.IsNotExist(err) || strings.TrimSpace(c.NodeAuthTokenPath) != "" {
				return nil, fmt.Errorf("read streaming node-auth %q: %w", nodeAuthPath, err)
			}
		} else {
			cfg := registryauth.Config{Mode: registryauth.ExternalMode}
			if len(strings.TrimSpace(string(raw))) > 0 {
				if err := yaml.UnmarshalStrict(raw, &cfg); err != nil {
					return nil, fmt.Errorf("parse streaming node-auth %q: %w", nodeAuthPath, err)
				}
			}

			if err := cfg.Validate(); err != nil {
				return nil, fmt.Errorf("invalid streaming node-auth %q: %w", nodeAuthPath, err)
			}

			if cfg.Mode == registryauth.IdentityBindingMode {
				provider, err := streamingapi.NewIdentityBindingCredentials(cfg, c.NodeAuthTokenPath)
				if err != nil {
					return nil, err
				}

				fallbacks = append(fallbacks, provider)
			}
		}
	}

	if len(static) == 0 && len(fallbacks) == 0 {
		return nil, nil
	}

	return streamingapi.NewCompositeCredentialProvider(static, fallbacks...), nil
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
