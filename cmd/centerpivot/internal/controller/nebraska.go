// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"fmt"
	"net"
	"net/http"
	"sync"
	"time"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
)

// Nebraska sends update checks, and reports failed updates to end their
// grants, and finished ones its agent couldn't report. ca holds the PEM
// certificates that sign Nebraska's; with none, the system's are used.
type Nebraska interface {
	UpdateCheck(ctx context.Context, ca string, check omaha.Check) (omaha.Result, error)
	ReportFailure(ctx context.Context, ca string, check omaha.Check) error
	ReportSuccess(ctx context.Context, ca string, check omaha.Check, from string) error
}

const (
	// nebraskaTimeout bounds one request, and connectTimeout connecting
	// to a server and setting up TLS with it.
	nebraskaTimeout = 30 * time.Second
	connectTimeout  = 5 * time.Second
	// unreachableMin and unreachableMax bound how long a server that didn't
	// answer isn't tried again, doubling each time it doesn't.
	unreachableMin = 10 * time.Second
	unreachableMax = 5 * time.Minute
)

// HTTPNebraska talks to Nebraska over HTTPS, with one client per set of CA
// certificates. A server that couldn't be reached, or didn't answer in time,
// isn't tried again for a while, so one that's down costs the reconciler's
// workers little: its requests fail at once, without being sent.
type HTTPNebraska struct {
	// Now is the clock for when servers are tried again; time.Now if nil.
	Now func() time.Time

	mu      sync.Mutex
	clients map[string]*omaha.Client
	down    map[string]unreachable
}

// unreachable is when to try a server that didn't answer again, and how long
// the wait was.
type unreachable struct {
	until time.Time
	wait  time.Duration
}

// UpdateCheck implements Nebraska.
func (n *HTTPNebraska) UpdateCheck(ctx context.Context, ca string, check omaha.Check) (omaha.Result, error) {
	var result omaha.Result

	err := n.send(ca, check.Server, func(client *omaha.Client) error {
		var err error

		result, err = client.UpdateCheck(ctx, check)

		return err
	})

	return result, err
}

// ReportFailure implements Nebraska.
func (n *HTTPNebraska) ReportFailure(ctx context.Context, ca string, check omaha.Check) error {
	return n.send(ca, check.Server, func(client *omaha.Client) error {
		return client.ReportFailure(ctx, check)
	})
}

// ReportSuccess implements Nebraska.
func (n *HTTPNebraska) ReportSuccess(ctx context.Context, ca string, check omaha.Check, from string) error {
	return n.send(ca, check.Server, func(client *omaha.Client) error {
		return client.ReportSuccess(ctx, check, from)
	})
}

// send makes one request to server, unless it didn't answer recently, and
// records whether it did.
func (n *HTTPNebraska) send(ca, server string, request func(*omaha.Client) error) error {
	if until, ok := n.unreachableUntil(server); ok {
		return fmt.Errorf("%w: %s didn't answer recently, and isn't tried again until %s",
			omaha.ErrNotSent, server, until.Format(time.RFC3339))
	}

	client, err := n.client(ca)
	if err != nil {
		return err
	}

	err = request(client)
	n.record(server, err)

	return err
}

func (n *HTTPNebraska) now() time.Time {
	if n.Now != nil {
		return n.Now()
	}

	return time.Now()
}

// unreachableUntil returns when server, which didn't answer recently, is tried
// again, if that's later than now.
func (n *HTTPNebraska) unreachableUntil(server string) (time.Time, bool) {
	n.mu.Lock()
	defer n.mu.Unlock()

	down, ok := n.down[server]
	if !ok || !n.now().Before(down.until) {
		return time.Time{}, false
	}

	return down.until, true
}

// record notes whether server answered: a request that couldn't reach it, or
// that it didn't answer in time, keeps it from being tried for a while, longer
// each time.
func (n *HTTPNebraska) record(server string, err error) {
	var netErr net.Error

	didntAnswer := errors.Is(err, omaha.ErrNotSent) || errors.Is(err, context.DeadlineExceeded) ||
		(errors.As(err, &netErr) && netErr.Timeout())

	n.mu.Lock()
	defer n.mu.Unlock()

	if !didntAnswer {
		delete(n.down, server)

		return
	}

	wait := unreachableMin
	if down, ok := n.down[server]; ok {
		wait = min(2*down.wait, unreachableMax)
	}

	if n.down == nil {
		n.down = map[string]unreachable{}
	}

	n.down[server] = unreachable{until: n.now().Add(wait), wait: wait}
}

// certPool returns the PEM certificates in ca as a pool.
func certPool(ca string) (*x509.CertPool, error) {
	pool := x509.NewCertPool()
	if !pool.AppendCertsFromPEM([]byte(ca)) {
		return nil, errors.New("its ca.crt holds no PEM certificate")
	}

	return pool, nil
}

func (n *HTTPNebraska) client(ca string) (*omaha.Client, error) {
	n.mu.Lock()
	defer n.mu.Unlock()

	if client, ok := n.clients[ca]; ok {
		return client, nil
	}

	transport, ok := http.DefaultTransport.(*http.Transport)
	if !ok {
		return nil, errors.New("the default HTTP transport isn't an *http.Transport")
	}

	transport = transport.Clone()
	transport.DialContext = (&net.Dialer{Timeout: connectTimeout, KeepAlive: 30 * time.Second}).DialContext
	transport.TLSHandshakeTimeout = connectTimeout

	if ca != "" {
		pool, err := certPool(ca)
		if err != nil {
			return nil, err
		}

		transport.TLSClientConfig = &tls.Config{RootCAs: pool, MinVersion: tls.VersionTLS12}
	}

	if n.clients == nil {
		n.clients = map[string]*omaha.Client{}
	}

	client := &omaha.Client{HTTP: &http.Client{Transport: transport, Timeout: nebraskaTimeout}}
	n.clients[ca] = client

	return client, nil
}
