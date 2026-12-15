// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
)

func TestUnsentChecks(t *testing.T) {
	t.Parallel()

	t.Run("only a check's first send is its first", func(t *testing.T) {
		t.Parallel()

		var unsent unsentChecks

		unsent.recorded("acl-1", start)
		assert.True(t, unsent.sending("acl-1", start))
		assert.False(t, unsent.sending("acl-1", start), "a second send may follow a grant the first took")
	})

	t.Run("a check this process didn't record", func(t *testing.T) {
		t.Parallel()

		var unsent unsentChecks

		assert.False(t, unsent.sending("acl-1", start))
	})

	t.Run("another check of the same Machine", func(t *testing.T) {
		t.Parallel()

		var unsent unsentChecks

		unsent.recorded("acl-1", start)
		assert.False(t, unsent.sending("acl-1", start.Add(time.Second)))
		assert.False(t, unsent.sending("acl-1", start), "forgotten once a send is seen")
	})

	t.Run("checks of other Machines are kept apart", func(t *testing.T) {
		t.Parallel()

		var unsent unsentChecks

		unsent.recorded("acl-1", start)
		unsent.recorded("acl-2", start)
		assert.True(t, unsent.sending("acl-2", start))
		assert.True(t, unsent.sending("acl-1", start))
	})

	t.Run("a check never sent is forgotten in time", func(t *testing.T) {
		t.Parallel()

		var unsent unsentChecks

		unsent.recorded("gone", start)
		unsent.recorded("acl-1", start.Add(unsentFor+time.Second))
		assert.NotContains(t, unsent.checks, "gone")
		assert.Contains(t, unsent.checks, "acl-1")
	})
}
