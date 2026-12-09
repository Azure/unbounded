// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/Azure/unbounded/cmd/centerpivot/internal/omaha"
)

// TestHTTPNebraskaDoesntWaitOnAServerThatDidntAnswer checks that a server a
// request couldn't reach isn't tried again for a while, longer each time, so
// requests to it fail at once without being sent, and that one that answers
// is tried again at once.
func TestHTTPNebraskaDoesntWaitOnAServerThatDidntAnswer(t *testing.T) {
	t.Parallel()

	var answered atomic.Int32

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		answered.Add(1)

		_, _ = io.WriteString(w, `<response protocol="3.0"><app appid="`+aclApp+`" status="ok"><updatecheck status="noupdate"></updatecheck></app></response>`)
	}))
	t.Cleanup(server.Close)

	closed := httptest.NewServer(http.NotFoundHandler())
	closed.Close()

	now := start
	n := &HTTPNebraska{Now: func() time.Time { return now }}

	check := func(url string) omaha.Check {
		return omaha.Check{Server: url, AppID: aclApp, Track: "stable", MachineID: "ebb9a2bb-9365-d34e-133f-8da0664e7366", Version: running, Arch: "amd64"}
	}

	_, err := n.UpdateCheck(t.Context(), "", check(closed.URL))
	require.ErrorIs(t, err, omaha.ErrNotSent, "the connection was refused")

	_, err = n.UpdateCheck(t.Context(), "", check(closed.URL))
	require.ErrorIs(t, err, omaha.ErrNotSent)
	assert.Contains(t, err.Error(), "didn't answer recently", "not tried again yet")

	now = now.Add(unreachableMin)
	_, err = n.UpdateCheck(t.Context(), "", check(closed.URL))
	assert.NotContains(t, err.Error(), "didn't answer recently", "tried again")

	now = now.Add(unreachableMin)
	_, err = n.UpdateCheck(t.Context(), "", check(closed.URL))
	assert.Contains(t, err.Error(), "didn't answer recently", "waiting twice as long now")

	// Another server isn't kept waiting.
	result, err := n.UpdateCheck(t.Context(), "", check(server.URL))
	require.NoError(t, err)
	assert.Equal(t, omaha.NoUpdate, result.Kind)

	// A server that didn't answer is tried again once its wait is over, and
	// at once after it answers.
	n.record(server.URL, omaha.ErrNotSent)
	require.ErrorIs(t, n.ReportFailure(t.Context(), "", check(server.URL)), omaha.ErrNotSent)
	assert.Equal(t, int32(1), answered.Load(), "not sent")

	now = now.Add(unreachableMin)
	_, err = n.UpdateCheck(t.Context(), "", check(server.URL))
	require.NoError(t, err)

	_, err = n.UpdateCheck(t.Context(), "", check(server.URL))
	require.NoError(t, err)
	assert.Equal(t, int32(3), answered.Load())
}

// TestHTTPNebraskaKeepsTryingAServerThatAnswers checks that an answer, even an
// error, shows the server answers, so it isn't kept waiting.
func TestHTTPNebraskaKeepsTryingAServerThatAnswers(t *testing.T) {
	t.Parallel()

	server := httptest.NewServer(http.NotFoundHandler())
	t.Cleanup(server.Close)

	n := &HTTPNebraska{}
	check := omaha.Check{Server: server.URL, AppID: aclApp, Track: "stable", MachineID: "ebb9a2bb-9365-d34e-133f-8da0664e7366", Version: running, Arch: "amd64"}

	for range 2 {
		_, err := n.UpdateCheck(t.Context(), "", check)
		require.ErrorIs(t, err, omaha.ErrNotOmaha)
		assert.False(t, errors.Is(err, omaha.ErrNotSent), "sent each time")
	}
}
