// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package gantrytest runs Gantry's Racer-mode registry mirror in process, for
// tests in other components that pull images through Gantry. The rest of
// Gantry is private to cmd/gantry, so these tests reach it only through this
// package.
package gantrytest

import (
	"context"
	"net/http"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/config"
	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
	"github.com/Azure/unbounded/cmd/gantry/internal/mirror"
	"github.com/Azure/unbounded/cmd/gantry/internal/origin"
	"github.com/Azure/unbounded/cmd/gantry/internal/racer"
	"github.com/Azure/unbounded/pkg/racersdk"
)

// Upstream is a registry that Gantry mirrors.
type Upstream struct {
	// Name is the registry host clients address, e.g. "registry.example".
	Name string
	// Endpoint is the URL Gantry pulls from.
	Endpoint string
}

// Client reads objects from a Racer cache. *racersdk.Client implements it.
type Client interface {
	Get(context.Context, racersdk.Request, ...racersdk.ReadOptions) (*racersdk.Object, error)
	Stat(context.Context, racersdk.Request) (racersdk.Metadata, error)
}

// Racer is Gantry configured for its Racer backend, with the registry origin
// that its origin callback and mirror share.
type Racer struct {
	cfg    *config.Config
	origin *origin.Client
}

// NewRacer configures Gantry to serve cache from upstreams.
func NewRacer(cache string, upstreams ...Upstream) (*Racer, error) {
	cfg := &config.Config{RacerCache: cache}
	for _, upstream := range upstreams {
		cfg.UpstreamRegistries = append(cfg.UpstreamRegistries, config.UpstreamRegistry{Name: upstream.Name, Endpoint: upstream.Endpoint})
	}

	client, err := origin.New(cfg)
	if err != nil {
		return nil, err
	}

	return &Racer{cfg: cfg, origin: client}, nil
}

// Origin returns the callback a Racer origin serves for Gantry. It fetches
// objects from the upstream registries.
func (r *Racer) Origin() racersdk.Origin {
	return racer.Origin(r.cfg, r.origin)
}

// MirrorOptions adjusts the mirror Mirror returns.
type MirrorOptions struct {
	// NoRetries makes each read through the client a single attempt.
	NoRetries bool
	// WriteTimeout, when set, wraps the mirror with the per-request write
	// timeout Gantry's agent applies.
	WriteTimeout time.Duration
}

// Mirror returns Gantry's registry mirror, reading content through client.
func (r *Racer) Mirror(client Client, opts MirrorOptions) http.Handler {
	var handlerOpts []racer.HandlerOption
	if opts.NoRetries {
		handlerOpts = append(handlerOpts, racer.WithRetryBudget(0))
	}

	content := racer.NewHandler(client, r.origin, nil, handlerOpts...)

	handler := mirror.New(r.cfg, nil, r.origin, mirror.WithContentBackend(content)).Handler()
	if opts.WriteTimeout > 0 {
		handler = racer.WrapHTTP(handler, opts.WriteTimeout, nil)
	}

	return handler
}

// BlobRequest returns the Racer request Gantry makes for a blob.
func BlobRequest(registry, repository, blobDigest string) (racersdk.Request, error) {
	return request(registry, repository, blobDigest, ifaces.KindBlob)
}

// ManifestRequest returns the Racer request Gantry makes for a manifest
// addressed by digest.
func ManifestRequest(registry, repository, manifestDigest string) (racersdk.Request, error) {
	return request(registry, repository, manifestDigest, ifaces.KindManifest)
}

func request(registry, repository, value string, kind ifaces.OriginRefKind) (racersdk.Request, error) {
	d, err := digest.Parse(value)
	if err != nil {
		return racersdk.Request{}, err
	}

	return racer.Request(ifaces.OriginRef{Registry: registry, Repository: repository, Digest: d, Kind: kind}, "")
}
