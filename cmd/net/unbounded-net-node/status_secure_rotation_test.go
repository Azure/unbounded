// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"math/big"
	"sync/atomic"
	"testing"
	"time"
)

func TestNodeServingCertificateRefreshOnCAChange(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()

	var mountedCA atomic.Value
	mountedCA.Store("old")

	var (
		current    atomic.Pointer[tls.Certificate]
		failedOnce atomic.Bool
	)

	attempts := make(chan string, 4)

	done := make(chan struct{})
	go func() {
		defer close(done)

		refreshNodeServingCertificate(ctx, "node-a", &current,
			func() ([]byte, error) { return []byte(mountedCA.Load().(string)), nil },
			func(_ context.Context, name string) (tls.Certificate, error) {
				if name != "node-a" {
					return tls.Certificate{}, errors.New("wrong node")
				}

				ca := mountedCA.Load().(string)
				if ca == "new" && !failedOnce.Swap(true) {
					attempts <- "failed"
					return tls.Certificate{}, errors.New("controller temporarily unavailable")
				}

				attempts <- ca

				serial := big.NewInt(1)
				if ca == "new" {
					serial = big.NewInt(2)
				}

				return tls.Certificate{Leaf: &x509.Certificate{SerialNumber: serial}}, nil
			}, time.Millisecond)
	}()

	t.Cleanup(func() {
		cancel()
		<-done
	})

	wait := func(want string) {
		t.Helper()

		select {
		case got := <-attempts:
			if got != want {
				t.Fatalf("certificate request = %q, want %q", got, want)
			}
		case <-time.After(2 * time.Second):
			t.Fatalf("timed out waiting for %q certificate request", want)
		}
	}
	wait("old")

	waitForSerial := func(serial int64) {
		t.Helper()

		deadline := time.After(2 * time.Second)

		ticker := time.NewTicker(time.Millisecond)
		defer ticker.Stop()

		for {
			if cert := current.Load(); cert != nil && cert.Leaf.SerialNumber.Int64() == serial {
				return
			}

			select {
			case <-deadline:
				t.Fatalf("node did not serve certificate serial %d", serial)
			case <-ticker.C:
			}
		}
	}
	waitForSerial(1)
	mountedCA.Store("new")
	wait("failed")

	if cert := current.Load(); cert == nil || cert.Leaf.SerialNumber.Int64() != 1 {
		t.Fatal("failed rotation discarded working old certificate")
	}

	wait("new")
	waitForSerial(2)

	select {
	case extra := <-attempts:
		t.Fatalf("certificate request repeated without another rotation: %s", extra)
	case <-time.After(20 * time.Millisecond):
	}
}
