// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package main

import (
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"
)

// A snapshotter that exits removes its socket, and one that is killed leaves it
// with nobody listening. Neither serves, so neither may be selected again.
func TestServing(t *testing.T) {
	socket := filepath.Join(t.TempDir(), "s.sock")
	if serving(socket) {
		t.Fatal("serving without a socket")
	}

	listener, err := net.ListenUnix("unix", &net.UnixAddr{Name: socket, Net: "unix"})
	if err != nil {
		t.Fatal(err)
	}

	listener.SetUnlinkOnClose(false)

	if !serving(socket) {
		t.Fatal("not serving while a process listens")
	}

	if err := listener.Close(); err != nil {
		t.Fatal(err)
	}

	if _, err := os.Stat(socket); err != nil {
		t.Fatalf("the killed snapshotter's socket must remain for this test: %v", err)
	}

	if serving(socket) {
		t.Fatal("serving on a socket nobody listens on")
	}
}

// The watch returns once the snapshotter stops serving, and not while it
// serves.
func TestWatchSnapshotterReturnsOnceItStopsServing(t *testing.T) {
	socket := filepath.Join(t.TempDir(), "s.sock")

	listener, err := net.ListenUnix("unix", &net.UnixAddr{Name: socket, Net: "unix"})
	if err != nil {
		t.Fatal(err)
	}

	listener.SetUnlinkOnClose(false)

	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}

			_ = conn.Close() //nolint:errcheck // the test only accepts
		}
	}()

	stopped := make(chan struct{})

	go func() {
		watchSnapshotter(socket, 10*time.Millisecond, 3)
		close(stopped)
	}()

	select {
	case <-stopped:
		t.Fatal("watch returned while the snapshotter served")
	case <-time.After(300 * time.Millisecond):
	}

	if err := listener.Close(); err != nil {
		t.Fatal(err)
	}

	if _, err := os.Stat(socket); err != nil {
		t.Fatalf("the killed snapshotter's socket must remain for this test: %v", err)
	}

	select {
	case <-stopped:
	case <-time.After(5 * time.Second):
		t.Fatal("watch did not return after the snapshotter stopped serving")
	}
}
