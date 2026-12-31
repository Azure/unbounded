// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package netlink

import (
	"context"
	"errors"
	"sync/atomic"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/vishvananda/netlink"
)

const waitFor = 5 * time.Second

// fakeSubscription is one subscription that a fakeSubscriber accepted.
type fakeSubscription[T any] struct {
	ch   chan<- T
	done <-chan struct{}
}

// fakeSubscriber stands in for one netlink subscribe function.
type fakeSubscriber[T any] struct {
	calls    atomic.Int32
	failures atomic.Int32 // number of upcoming calls to reject
	opened   chan fakeSubscription[T]
}

func newFakeSubscriber[T any]() *fakeSubscriber[T] {
	return &fakeSubscriber[T]{opened: make(chan fakeSubscription[T], 8)}
}

func (f *fakeSubscriber[T]) subscribe(ch chan<- T, done <-chan struct{}) error {
	f.calls.Add(1)

	if f.failures.Add(-1) >= 0 {
		return errors.New("subscribe failed")
	}

	f.opened <- fakeSubscription[T]{ch: ch, done: done}

	return nil
}

// next returns the next accepted subscription.
func (f *fakeSubscriber[T]) next(t *testing.T) fakeSubscription[T] {
	t.Helper()

	select {
	case s := <-f.opened:
		return s
	case <-time.After(waitFor):
		t.Fatal("timed out waiting for a subscription")
		return fakeSubscription[T]{}
	}
}

// fakeNetlink replaces the netlink calls of the cache. The kernel it stands
// for has a single link, eth0.
type fakeNetlink struct {
	link  *fakeSubscriber[netlink.LinkUpdate]
	addr  *fakeSubscriber[netlink.AddrUpdate]
	route *fakeSubscriber[netlink.RouteUpdate]

	lists        atomic.Int32
	listFailures atomic.Int32 // number of upcoming link lists to reject
	linkSubs     atomic.Int32 // link subscribe calls made before the last list
}

func installFakeNetlink(t *testing.T) *fakeNetlink {
	t.Helper()

	f := &fakeNetlink{
		link:  newFakeSubscriber[netlink.LinkUpdate](),
		addr:  newFakeSubscriber[netlink.AddrUpdate](),
		route: newFakeSubscriber[netlink.RouteUpdate](),
	}

	oldLinkSubscribe, oldAddrSubscribe, oldRouteSubscribe := linkSubscribe, addrSubscribe, routeSubscribe
	oldLinkList, oldAddrList, oldRouteList := linkList, addrList, routeList
	oldMin, oldMax := minResubscribeDelay, maxResubscribeDelay

	t.Cleanup(func() {
		linkSubscribe, addrSubscribe, routeSubscribe = oldLinkSubscribe, oldAddrSubscribe, oldRouteSubscribe
		linkList, addrList, routeList = oldLinkList, oldAddrList, oldRouteList
		minResubscribeDelay, maxResubscribeDelay = oldMin, oldMax
	})

	linkSubscribe, addrSubscribe, routeSubscribe = f.link.subscribe, f.addr.subscribe, f.route.subscribe
	linkList = func() ([]netlink.Link, error) {
		f.linkSubs.Store(f.link.calls.Load())
		f.lists.Add(1)

		if f.listFailures.Add(-1) >= 0 {
			return nil, netlink.ErrDumpInterrupted
		}

		return []netlink.Link{dummyLink("eth0", 1)}, nil
	}
	addrList = func(netlink.Link, int) ([]netlink.Addr, error) { return nil, nil }
	routeList = func(netlink.Link, int) ([]netlink.Route, error) { return nil, nil }
	minResubscribeDelay, maxResubscribeDelay = time.Millisecond, 4*time.Millisecond

	return f
}

func dummyLink(name string, index int) netlink.Link {
	return &netlink.Dummy{LinkAttrs: netlink.LinkAttrs{Name: name, Index: index}}
}

// runningCache is a cache with its event loop running on a fakeNetlink.
type runningCache struct {
	cache    *NetlinkCache
	cancel   context.CancelFunc
	finished chan struct{}

	link  fakeSubscription[netlink.LinkUpdate]
	addr  fakeSubscription[netlink.AddrUpdate]
	route fakeSubscription[netlink.RouteUpdate]
}

func runCache(t *testing.T, f *fakeNetlink) *runningCache {
	t.Helper()

	subs := newSubscriptions()
	require.NoError(t, subs.open())

	ctx, cancel := context.WithCancel(context.Background())
	r := &runningCache{
		cache:    NewNetlinkCache(time.Hour),
		cancel:   cancel,
		finished: make(chan struct{}),
		link:     f.link.next(t),
		addr:     f.addr.next(t),
		route:    f.route.next(t),
	}

	go func() {
		defer close(r.finished)

		r.cache.run(ctx, subs)
	}()

	t.Cleanup(func() {
		cancel()
		<-r.finished
	})

	return r
}

func assertClosed(t *testing.T, done <-chan struct{}) {
	t.Helper()

	select {
	case <-done:
	case <-time.After(waitFor):
		t.Fatal("done channel was not closed")
	}
}

func TestNetlinkCacheResubscribesAfterLinkChannelCloses(t *testing.T) {
	f := installFakeNetlink(t)
	r := runCache(t, f)

	close(r.link.ch)

	resubscribed := f.link.next(t)
	assertClosed(t, r.link.done)

	require.Eventually(t, func() bool { return r.cache.HasLink("eth0") }, waitFor, time.Millisecond,
		"the cache was not resynced")
	assert.EqualValues(t, 2, f.linkSubs.Load(), "the list must follow the new subscription")

	resubscribed.ch <- netlink.LinkUpdate{Link: dummyLink("eth1", 2)}

	require.Eventually(t, func() bool { return r.cache.HasLink("eth1") }, waitFor, time.Millisecond,
		"an event from the new subscription was not applied")
	assert.EqualValues(t, 1, f.addr.calls.Load(), "open subscriptions must be kept")
	assert.EqualValues(t, 1, f.route.calls.Load(), "open subscriptions must be kept")
}

func TestNetlinkCacheResubscribesAfterAddrOrRouteChannelCloses(t *testing.T) {
	tests := map[string]func(*testing.T, *fakeNetlink, *runningCache) (old, replacement <-chan struct{}){
		"addr": func(t *testing.T, f *fakeNetlink, r *runningCache) (<-chan struct{}, <-chan struct{}) {
			close(r.addr.ch)
			return r.addr.done, f.addr.next(t).done
		},
		"route": func(t *testing.T, f *fakeNetlink, r *runningCache) (<-chan struct{}, <-chan struct{}) {
			close(r.route.ch)
			return r.route.done, f.route.next(t).done
		},
	}

	for name, closeChannel := range tests {
		t.Run(name, func(t *testing.T) {
			f := installFakeNetlink(t)
			r := runCache(t, f)

			old, replacement := closeChannel(t, f, r)

			assertClosed(t, old)
			require.Eventually(t, func() bool { return f.lists.Load() == 1 }, waitFor, time.Millisecond,
				"the cache was not resynced")
			assert.EqualValues(t, 4, f.link.calls.Load()+f.addr.calls.Load()+f.route.calls.Load(),
				"only the closed subscription must be opened again")

			select {
			case <-replacement:
				t.Fatal("the new subscription was closed")
			default:
			}
		})
	}
}

func TestNetlinkCacheRetriesFailedResubscribe(t *testing.T) {
	f := installFakeNetlink(t)
	r := runCache(t, f)

	f.link.failures.Store(2)
	close(r.link.ch)

	f.link.next(t)

	assert.EqualValues(t, 4, f.link.calls.Load(), "one first call, two rejected, one accepted")
	require.Eventually(t, func() bool { return r.cache.HasLink("eth0") }, waitFor, time.Millisecond)
}

func TestNetlinkCacheRetriesFailedResync(t *testing.T) {
	f := installFakeNetlink(t)
	r := runCache(t, f)

	f.listFailures.Store(1)
	close(r.link.ch)

	require.Eventually(t, func() bool { return r.cache.HasLink("eth0") }, waitFor, time.Millisecond,
		"the failed resync was not retried")
	assert.EqualValues(t, 2, f.lists.Load())
	assert.EqualValues(t, 2, f.link.calls.Load(), "the new subscription must be kept while resync is retried")
}

func TestNetlinkCacheClosesSubscriptionsWhenStopped(t *testing.T) {
	f := installFakeNetlink(t)
	r := runCache(t, f)

	r.cancel()

	assertClosed(t, r.finished)
	assertClosed(t, r.link.done)
	assertClosed(t, r.addr.done)
	assertClosed(t, r.route.done)
}

func TestNetlinkCacheStartReleasesSubscriptionsOnError(t *testing.T) {
	f := installFakeNetlink(t)
	f.addr.failures.Store(1)

	err := NewNetlinkCache(time.Hour).Start(context.Background())

	require.ErrorContains(t, err, "failed to subscribe to addr events")
	assertClosed(t, f.link.next(t).done)
	assertClosed(t, f.route.next(t).done)
}
