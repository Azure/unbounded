// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"sync"
	"time"

	unboundedv1alpha3 "github.com/Azure/unbounded/api/machina/v1alpha3"
)

// staleFor is how long a write is remembered. A cache that hasn't seen one by
// then has fallen behind for some other reason, which a pass can't wait out.
const staleFor = time.Minute

// Writes remembers the Machines whose state this process wrote, until its
// cache has surely seen each write. A pass that reads a Machine from before a
// write would act on the state the write replaced: its Node patch, which
// carries the Node's own resourceVersion, would succeed, and could take the
// Node back to that state, as by removing the taint from a node that has
// started to drain, before the pass's own write of the Machine fails. The
// reconciler and the scheduler share one, since both write Machines. A nil
// Writes remembers nothing.
type Writes struct {
	// Now is the clock for how long a write is remembered; time.Now if nil.
	Now func() time.Time

	mu sync.Mutex
	// written holds, for each Machine, the resourceVersions its writes
	// replaced, and when.
	written map[string][]written
	// A hold may already be durable before it appears in the app index.
	holds map[string]map[string]time.Time
}

func (w *Writes) held(app, machine string) {
	if w == nil || app == "" {
		return
	}

	w.mu.Lock()
	defer w.mu.Unlock()

	if w.holds == nil {
		w.holds = map[string]map[string]time.Time{}
	}

	now := w.now()
	for key, hosts := range w.holds {
		for host, at := range hosts {
			if now.Sub(at) >= staleFor {
				delete(hosts, host)
			}
		}

		if len(hosts) == 0 {
			delete(w.holds, key)
		}
	}

	if w.holds[app] == nil {
		w.holds[app] = map[string]time.Time{}
	}

	w.holds[app][machine] = now
}

func (w *Writes) recentHolds(app string) []string {
	if w == nil {
		return nil
	}

	w.mu.Lock()
	defer w.mu.Unlock()

	var hosts []string

	for machine, at := range w.holds[app] {
		if w.now().Sub(at) < staleFor {
			hosts = append(hosts, machine)
		}
	}

	return hosts
}

// written is a Machine's resourceVersion before a write, and when it was
// written.
type written struct {
	resourceVersion string
	at              time.Time
}

func (w *Writes) now() time.Time {
	if w.Now != nil {
		return w.Now()
	}

	return time.Now()
}

// wrote records that the Machine name, at resourceVersion, was written.
func (w *Writes) wrote(name, resourceVersion string) {
	if w == nil {
		return
	}

	w.mu.Lock()
	defer w.mu.Unlock()

	now := w.now()

	for machine, writes := range w.written {
		kept := writes[:0]

		for _, write := range writes {
			if now.Sub(write.at) < staleFor {
				kept = append(kept, write)
			}
		}

		if len(kept) == 0 {
			delete(w.written, machine)
		} else {
			w.written[machine] = kept
		}
	}

	if w.written == nil {
		w.written = map[string][]written{}
	}

	w.written[name] = append(w.written[name], written{resourceVersion: resourceVersion, at: now})
}

// Stale reports whether machine, as read, is from before a write this process
// made: its resourceVersion is one a write replaced, within staleFor. A
// version stays stale after the cache shows a later one, since a pass may have
// read the Machine before then. resourceVersions are compared only for
// equality, as Kubernetes asks.
func (w *Writes) Stale(machine *unboundedv1alpha3.Machine) bool {
	if w == nil {
		return false
	}

	w.mu.Lock()
	defer w.mu.Unlock()

	now := w.now()

	for _, write := range w.written[machine.Name] {
		if write.resourceVersion == machine.ResourceVersion && now.Sub(write.at) < staleFor {
			return true
		}
	}

	return false
}
