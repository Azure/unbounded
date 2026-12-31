// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package netlink

import (
	"context"
	"errors"
	"testing"
	"testing/synctest"
	"time"

	"github.com/vishvananda/netlink"
)

func newTestSubscription() *subscription {
	return &subscription{
		links:  make(chan netlink.LinkUpdate),
		addrs:  make(chan netlink.AddrUpdate),
		routes: make(chan netlink.RouteUpdate),
		done:   make(chan struct{}),
	}
}

func isClosed(ch <-chan struct{}) bool {
	select {
	case <-ch:
		return true
	default:
		return false
	}
}

func TestNetlinkCacheResubscribesWhenChannelCloses(t *testing.T) {
	tests := []struct {
		name              string
		closeChannel      func(*subscription)
		subscribeFailures int
		resyncFailures    int
	}{
		{name: "link channel", closeChannel: func(s *subscription) { close(s.links) }},
		{name: "addr channel", closeChannel: func(s *subscription) { close(s.addrs) }},
		{name: "route channel", closeChannel: func(s *subscription) { close(s.routes) }},
		{name: "subscribe fails", closeChannel: func(s *subscription) { close(s.links) }, subscribeFailures: 2},
		{name: "resync fails", closeChannel: func(s *subscription) { close(s.links) }, resyncFailures: 2},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				var (
					subs            []*subscription
					subscribeCalls  int
					resyncCalls     int
					subscribeFailed = tt.subscribeFailures
					resyncFailed    = tt.resyncFailures
				)

				c := NewNetlinkCache(time.Hour)
				c.subscribeFunc = func() (*subscription, error) {
					subscribeCalls++

					if subscribeFailed > 0 {
						subscribeFailed--
						return nil, errors.New("subscribe failed")
					}

					sub := newTestSubscription()
					subs = append(subs, sub)

					return sub, nil
				}
				c.resyncFunc = func() error {
					resyncCalls++

					if resyncFailed > 0 {
						resyncFailed--
						return errors.New("resync failed")
					}

					return nil
				}

				ctx, cancel := context.WithCancel(t.Context())
				defer cancel()

				first := newTestSubscription()
				go c.run(ctx, first)

				tt.closeChannel(first)
				time.Sleep(10 * resubscribeDelay)
				synctest.Wait()

				wantSubscribes := 1 + tt.subscribeFailures + tt.resyncFailures
				if subscribeCalls != wantSubscribes {
					t.Fatalf("subscribe calls = %d, want %d", subscribeCalls, wantSubscribes)
				}

				if want := 1 + tt.resyncFailures; resyncCalls != want {
					t.Fatalf("resync calls = %d, want %d", resyncCalls, want)
				}

				if !isClosed(first.done) {
					t.Error("ended subscription was not closed")
				}

				for i, sub := range subs[:len(subs)-1] {
					if !isClosed(sub.done) {
						t.Errorf("subscription %d with failed resync was not closed", i)
					}
				}

				// The new subscription must be in use.
				current := subs[len(subs)-1]
				current.links <- netlink.LinkUpdate{Link: &netlink.Dummy{
					LinkAttrs: netlink.LinkAttrs{Name: "veth0", Index: 7},
				}}

				synctest.Wait()

				if !c.HasLink("veth0") {
					t.Error("event from new subscription was not applied")
				}

				cancel()
				synctest.Wait()

				if !isClosed(current.done) {
					t.Error("subscription was not closed on cancel")
				}

				// Let the drain goroutines of the fake channels exit.
				for _, sub := range append(subs, first) {
					closeOpen(sub)
				}
			})
		})
	}
}

func TestNetlinkCacheStopsResubscribingOnCancel(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := NewNetlinkCache(time.Hour)
		c.subscribeFunc = func() (*subscription, error) {
			return nil, errors.New("subscribe failed")
		}

		ctx, cancel := context.WithCancel(t.Context())
		first := newTestSubscription()
		stopped := make(chan struct{})

		go func() {
			defer close(stopped)

			c.run(ctx, first)
		}()

		close(first.links)
		time.Sleep(3 * resubscribeDelay)
		cancel()
		synctest.Wait()

		if !isClosed(stopped) {
			t.Error("run did not return after cancel")
		}

		closeOpen(first)
	})
}

// closeOpen closes the channels of a fake subscription that are still open, as
// the library does after done is closed.
func closeOpen(s *subscription) {
	closeIfOpen(s.links)
	closeIfOpen(s.addrs)
	closeIfOpen(s.routes)
}

func closeIfOpen[T any](ch chan T) {
	select {
	case <-ch:
	default:
		close(ch)
	}
}
