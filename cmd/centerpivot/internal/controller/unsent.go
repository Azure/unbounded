// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"sync"
	"time"
)

// unsentFor is how long a recorded check is remembered, for one whose Machine
// went before it was sent.
const unsentFor = time.Hour

// unsentChecks remembers the update checks this process recorded and hasn't
// sent yet, by Machine. A check's first send can trust its own answer: one
// that took no grant leaves none to end. A check sent again, because the pass
// that sent it couldn't write its result, or one an earlier leader recorded,
// may have taken a grant when it was sent before, which only an answer that
// shows Nebraska has no grant open for the node rules out. The zero value is
// ready to use.
type unsentChecks struct {
	mu     sync.Mutex
	checks map[string]time.Time
}

// recorded remembers that the Machine's state now records a check, taken at
// at, that hasn't been sent.
func (u *unsentChecks) recorded(machine string, at time.Time) {
	u.mu.Lock()
	defer u.mu.Unlock()

	if u.checks == nil {
		u.checks = map[string]time.Time{}
	}

	for name, recordedAt := range u.checks {
		if at.Sub(recordedAt) > unsentFor {
			delete(u.checks, name)
		}
	}

	u.checks[machine] = at
}

// sending reports whether the Machine's check taken at at is being sent for
// the first time, and forgets it, so no later send of it is.
func (u *unsentChecks) sending(machine string, at time.Time) bool {
	u.mu.Lock()
	defer u.mu.Unlock()

	recordedAt, ok := u.checks[machine]
	delete(u.checks, machine)

	return ok && recordedAt.Equal(at)
}
