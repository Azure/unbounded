// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package redfish

import (
	"context"
	"sync"
)

// Pool manages Redfish clients for multiple BMCs. It reuses sessions
// to avoid creating and destroying a Redfish session on every reconcile.
// Safe for concurrent use.
type Pool struct {
	mu      sync.Mutex
	clients map[string]*entry
}

type entry struct {
	client            *Client
	certSHA           string
	user              string
	pass              string
	requestedDeviceID string
}

// NewPool returns a new empty client pool.
func NewPool() *Pool {
	return &Pool{clients: make(map[string]*entry)}
}

// Get returns a Client for the given BMC. A cached Client is reused when the
// URL, certificate, credentials and requested device ID all match. Rack
// managers derive their effective device ID from the URL path and ignore the
// requested device ID, so any request for the same rack URL can share one
// client.
func (p *Pool) Get(ctx context.Context, url, certSHA256, user, pass, deviceID string) (*Client, error) {
	p.mu.Lock()

	if e, ok := p.clients[url]; ok {
		if e.certSHA == certSHA256 && e.user == user && e.pass == pass {
			if e.requestedDeviceID == deviceID || e.client.rack != nil {
				p.mu.Unlock()
				return e.client, nil
			}
		} else {
			e.client.Close()
			delete(p.clients, url)
		}
	}

	p.mu.Unlock()

	c, err := Dial(ctx, url, certSHA256, user, pass, deviceID)
	if err != nil {
		return nil, err
	}

	p.mu.Lock()

	// Another goroutine may have created an entry while we were dialing.
	if e, ok := p.clients[url]; ok {
		if e.certSHA == certSHA256 && e.user == user && e.pass == pass && canReuseExistingClient(e.client, c) {
			// Keep the existing client and close our redundant connection.
			p.mu.Unlock()
			c.Close()

			return e.client, nil
		}

		// The certificate, credentials, or effective device changed; close
		// the stale entry.
		e.client.Close()
	}

	p.clients[url] = &entry{
		client:            c,
		certSHA:           certSHA256,
		user:              user,
		pass:              pass,
		requestedDeviceID: deviceID,
	}
	p.mu.Unlock()

	return c, nil
}

// canReuseExistingClient reports whether a cached client can serve a request
// that just dialed. A rack manager client is authoritative for its URL and
// ignores the requested device ID. A standard BMC client can only be reused
// when the dialed client resolved to the same system.
func canReuseExistingClient(existing, dialed *Client) bool {
	if existing.rack != nil {
		return true
	}

	if dialed.rack != nil {
		return false
	}

	return existing.deviceID == dialed.deviceID
}

// Close closes all cached Clients.
func (p *Pool) Close() {
	p.mu.Lock()
	defer p.mu.Unlock()

	for url, e := range p.clients {
		e.client.Close()
		delete(p.clients, url)
	}
}
