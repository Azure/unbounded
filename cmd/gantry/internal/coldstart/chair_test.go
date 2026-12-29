// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package coldstart_test

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/chairs"
	"github.com/Azure/unbounded/cmd/gantry/internal/coldstart"
	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces/fakes"
	"github.com/Azure/unbounded/cmd/gantry/internal/inflight"
)

type chairSnapshotStub struct {
	mu        sync.Mutex
	snapshot  chairs.Snapshot
	refreshes []chairs.ID
}

func (s *chairSnapshotStub) Snapshot(_ context.Context, _ int64) (chairs.Snapshot, error) {
	return s.snapshot, nil
}

func (s *chairSnapshotStub) RefreshChair(_ context.Context, id chairs.ID) (chairs.Chair, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	s.refreshes = append(s.refreshes, id)

	for _, chair := range s.snapshot.Chairs {
		if chair.ID == id {
			chair.Generation++
			return chair, nil
		}
	}

	return chairs.Chair{}, errors.New("chair not found")
}

type chairCoordStub struct {
	mu         sync.Mutex
	calls      []ifaces.ChairAssignment
	fail       map[uint64]error
	staleFirst map[uint64]bool
	outcomes   map[uint64]ifaces.PleasePullOutcome
	onCall     func(ifaces.ChairAssignment)
}

type boundedChairCoordStub struct {
	current atomic.Int32
	maximum atomic.Int32
	release chan struct{}
	started chan struct{}
}

func (s *boundedChairCoordStub) PleasePullChair(_ context.Context, _ ifaces.PeerEndpoint, _, _ string, _ ifaces.OriginRefKind, digests []digest.Digest, _ ifaces.ChairAssignment) ([]ifaces.PleasePullOutcome, error) {
	current := s.current.Add(1)
	defer s.current.Add(-1)

	for {
		maximum := s.maximum.Load()
		if current <= maximum || s.maximum.CompareAndSwap(maximum, current) {
			break
		}
	}

	s.started <- struct{}{}

	<-s.release

	outcomes := make([]ifaces.PleasePullOutcome, 0, len(digests))
	for _, d := range digests {
		outcomes = append(outcomes, ifaces.PleasePullOutcome{Digest: d, Outcome: ifaces.PleasePullStarted})
	}

	return outcomes, nil
}

func (s *chairCoordStub) PleasePullChair(_ context.Context, _ ifaces.PeerEndpoint, _, _ string, _ ifaces.OriginRefKind, digests []digest.Digest, assignment ifaces.ChairAssignment) ([]ifaces.PleasePullOutcome, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	s.calls = append(s.calls, assignment)
	if s.onCall != nil {
		s.onCall(assignment)
	}

	if err := s.fail[assignment.ChairID]; err != nil {
		return nil, err
	}

	status := ifaces.PleasePullStarted
	configured, hasConfigured := s.outcomes[assignment.ChairID]

	if s.staleFirst[assignment.ChairID] {
		delete(s.staleFirst, assignment.ChairID)

		status = ifaces.PleasePullStaleChair
	}

	out := make([]ifaces.PleasePullOutcome, 0, len(digests))
	for _, d := range digests {
		if hasConfigured {
			configured.Digest = d
			out = append(out, configured)
		} else {
			out = append(out, ifaces.PleasePullOutcome{Digest: d, Outcome: status})
		}
	}

	return out, nil
}

type backupDiscovery struct {
	ready atomic.Bool
}

func (d *backupDiscovery) FindProviders(context.Context, digest.Digest) ([]ifaces.Provider, error) {
	if d.ready.Load() {
		return []ifaces.Provider{{NodeID: "backup", Addr: "backup:5001"}}, nil
	}

	return nil, nil
}

func (*backupDiscovery) Health() float64 { return 1 }

type peerMetadataStub struct {
	mu               sync.Mutex
	failures         map[string]error
	failureSequences map[string][]error
	calls            map[string]int
}

func (s *peerMetadataStub) HeadFromPeer(_ context.Context, addr string, _ ifaces.OriginRef) (int64, string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	if s.calls == nil {
		s.calls = map[string]int{}
	}

	s.calls[addr]++
	if len(s.failureSequences[addr]) > 0 {
		err := s.failureSequences[addr][0]
		s.failureSequences[addr] = s.failureSequences[addr][1:]

		return 1, "application/octet-stream", err
	}

	return 1, "application/octet-stream", s.failures[addr]
}

func (s *peerMetadataStub) callCount(addr string) int {
	s.mu.Lock()
	defer s.mu.Unlock()

	return s.calls[addr]
}

// Chairs that fail to reply are left out of the cohort rather than replaced.
// Backfilling to SeedCount used to pull ranks 8..10 into the cohort, which put
// three more nodes on the origin for a layer the top of the ranking was
// already fetching.
func TestChairResolverDoesNotBackfillFailedSeeds(t *testing.T) {
	d := digest.MustParse("sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
	snapshot := fullChairSnapshot(5)
	ranked := chairs.Rank(snapshot, d, chairs.DefaultCount)

	coord := &chairCoordStub{fail: map[uint64]error{}}
	for _, chair := range ranked[:3] {
		coord.fail[uint64(chair.ID)] = errors.New("dial failed")
	}

	resolver := newTestChairResolver(&chairSnapshotStub{snapshot: snapshot}, coord, &stubDisco{
		providers: [][]ifaces.Provider{{{NodeID: "seed", Addr: "seed:5001"}}},
	})

	resolution, err := resolver.Resolve(context.Background(), d, ifaces.KindBlob, "registry.example.com", "repo/image", 0)
	if err != nil {
		t.Fatalf("Resolve: %v", err)
	}

	if len(resolution.Providers) != 1 || resolution.Providers[0].NodeID != "seed" {
		t.Fatalf("providers = %+v", resolution.Providers)
	}

	seeds := make(map[uint64]struct{}, chairs.SeedCount)
	for _, chair := range ranked[:chairs.SeedCount] {
		seeds[uint64(chair.ID)] = struct{}{}
	}

	coord.mu.Lock()
	defer coord.mu.Unlock()

	for _, call := range coord.calls {
		if _, ok := seeds[call.ChairID]; !ok {
			t.Fatalf("recruited chair %d from beyond the seed cohort", call.ChairID)
		}
	}
}

func TestChairResolverUsesAvailableSmallCohort(t *testing.T) {
	d := digest.MustParse("sha256:abababababababababababababababababababababababababababababababab")
	snapshot := fullChairSnapshot(5)
	snapshot.Chairs = snapshot.Chairs[:3]
	coord := &chairCoordStub{}
	resolver := coldstart.NewChairResolver(coldstart.ChairOptions{
		Chairs:       &chairSnapshotStub{snapshot: snapshot},
		Discovery:    &stubDisco{providers: [][]ifaces.Provider{{{NodeID: "seed", Addr: "seed:5001"}}}},
		PeerMetadata: &peerMetadataStub{},
		Coord:        coord,
		Inflight:     inflight.New(inflight.DefaultStalls(), nil),
		SelfPeerID:   "self",
		CurrentEpoch: func() int64 { return 5 },
		SeedCount:    50,
	})

	if _, err := resolver.Resolve(context.Background(), d, ifaces.KindBlob, "registry.example.com", "repo/image", 0); err != nil {
		t.Fatalf("Resolve: %v", err)
	}

	coord.mu.Lock()
	defer coord.mu.Unlock()

	if len(coord.calls) != 3 {
		t.Fatalf("chair calls = %d; want 3 available chairs", len(coord.calls))
	}
}

func TestChairResolverPreservesHolderToSeedRatio(t *testing.T) {
	tests := []struct {
		holders int
		seeds   int
	}{
		{holders: 64, seeds: 8},
		{holders: 32, seeds: 4},
		{holders: 16, seeds: 2},
		{holders: 9, seeds: 2},
		{holders: 8, seeds: 1},
		{holders: 3, seeds: 1},
		{holders: 2, seeds: 1},
		{holders: 1, seeds: 1},
	}

	for _, test := range tests {
		t.Run(fmt.Sprintf("holders=%d", test.holders), func(t *testing.T) {
			d := digest.MustParse("sha256:abababababababababababababababababababababababababababababababab")
			snapshot := fullChairSnapshot(5)
			snapshot.Chairs = snapshot.Chairs[:test.holders]
			coord := &chairCoordStub{}
			resolver := coldstart.NewChairResolver(coldstart.ChairOptions{
				Chairs:       &chairSnapshotStub{snapshot: snapshot},
				Discovery:    &stubDisco{providers: [][]ifaces.Provider{{{NodeID: "seed", Addr: "seed:5001"}}}},
				PeerMetadata: &peerMetadataStub{},
				Coord:        coord,
				Inflight:     inflight.New(inflight.DefaultStalls(), nil),
				SelfPeerID:   "self",
				CurrentEpoch: func() int64 { return 5 },
				ChairCount:   chairs.DefaultCount,
				SeedCount:    chairs.SeedCount,
			})

			if _, err := resolver.Resolve(context.Background(), d, ifaces.KindBlob, "registry.example.com", "repo/image", 0); err != nil {
				t.Fatalf("Resolve: %v", err)
			}

			coord.mu.Lock()
			calls := len(coord.calls)
			coord.mu.Unlock()

			if calls != test.seeds {
				t.Fatalf("chair calls = %d; want %d", calls, test.seeds)
			}
		})
	}
}

func TestChairPrefetchPreservesHolderToSeedRatio(t *testing.T) {
	d := digest.MustParse("sha256:cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd")
	snapshot := fullChairSnapshot(5)
	snapshot.Chairs = snapshot.Chairs[:32]
	coord := &chairCoordStub{}
	resolver := coldstart.NewChairResolver(coldstart.ChairOptions{
		Chairs:       &chairSnapshotStub{snapshot: snapshot},
		Discovery:    &stubDisco{},
		PeerMetadata: &peerMetadataStub{},
		Coord:        coord,
		Inflight:     inflight.New(inflight.DefaultStalls(), nil),
		SelfPeerID:   "self",
		CurrentEpoch: func() int64 { return 5 },
		ChairCount:   chairs.DefaultCount,
		SeedCount:    chairs.SeedCount,
	})

	err := resolver.PrefetchManifestChildren(context.Background(), d, []coldstart.ChildDigest{{
		Digest: d,
		Kind:   ifaces.KindBlob,
	}}, "registry.example.com", "repo/image")
	if err != nil {
		t.Fatalf("PrefetchManifestChildren: %v", err)
	}

	coord.mu.Lock()
	calls := len(coord.calls)
	coord.mu.Unlock()

	if calls != 4 {
		t.Fatalf("chair calls = %d; want 4", calls)
	}
}

func TestChairPrefetchUsesDeterministicCoordinators(t *testing.T) {
	manifestDigest := digest.MustParse("sha256:edededededededededededededededededededededededededededededededed")
	childDigest := digest.MustParse("sha256:cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd")
	snapshot := fullChairSnapshot(5)
	coordinators := chairs.Rank(snapshot, manifestDigest, chairs.Count)[:3]

	coordinatorSet := make(map[ifaces.NodeID]struct{}, len(coordinators))
	for _, chair := range coordinators {
		coordinatorSet[chair.Holder.PeerID] = struct{}{}
	}

	callers := 0

	for _, chair := range snapshot.Chairs {
		coord := &chairCoordStub{}
		resolver := coldstart.NewChairResolver(coldstart.ChairOptions{
			Chairs:                      &chairSnapshotStub{snapshot: snapshot},
			Discovery:                   &stubDisco{},
			PeerMetadata:                &peerMetadataStub{},
			Coord:                       coord,
			Inflight:                    inflight.New(inflight.DefaultStalls(), nil),
			SelfPeerID:                  chair.Holder.PeerID,
			CurrentEpoch:                func() int64 { return 5 },
			ChairCount:                  chairs.Count,
			SeedCount:                   chairs.SeedCount,
			PrefetchCoordinatorReplicas: 3,
		})

		if err := resolver.PrefetchStreamingManifestChildren(context.Background(), manifestDigest, []coldstart.ChildDigest{{
			Digest: childDigest,
			Kind:   ifaces.KindBlob,
		}}, "registry.example.com", "repo/image"); err != nil {
			t.Fatalf("PrefetchStreamingManifestChildren for %s: %v", chair.Holder.PeerID, err)
		}

		coord.mu.Lock()
		calls := len(coord.calls)
		coord.mu.Unlock()

		_, coordinator := coordinatorSet[chair.Holder.PeerID]
		if coordinator {
			callers++

			if calls != chairs.SeedCount {
				t.Fatalf("coordinator %s calls = %d, want %d", chair.Holder.PeerID, calls, chairs.SeedCount)
			}
		} else if calls != 0 {
			t.Fatalf("non-coordinator %s made %d calls", chair.Holder.PeerID, calls)
		}
	}

	if callers != 3 {
		t.Fatalf("coordinator callers = %d, want 3", callers)
	}
}

func TestRegularChairPrefetchIgnoresStreamingCoordinatorLimit(t *testing.T) {
	manifestDigest := digest.MustParse("sha256:edededededededededededededededededededededededededededededededed")
	childDigest := digest.MustParse("sha256:cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd")
	coord := &chairCoordStub{}
	resolver := coldstart.NewChairResolver(coldstart.ChairOptions{
		Chairs:                      &chairSnapshotStub{snapshot: fullChairSnapshot(5)},
		Discovery:                   &stubDisco{},
		PeerMetadata:                &peerMetadataStub{},
		Coord:                       coord,
		Inflight:                    inflight.New(inflight.DefaultStalls(), nil),
		SelfPeerID:                  "not-a-chair-holder",
		CurrentEpoch:                func() int64 { return 5 },
		ChairCount:                  chairs.Count,
		SeedCount:                   chairs.SeedCount,
		PrefetchCoordinatorReplicas: 1,
		PrefetchMaxConcurrentGroups: 1,
		PrefetchDispatchJitter:      time.Hour,
	})

	if err := resolver.PrefetchManifestChildren(context.Background(), manifestDigest, []coldstart.ChildDigest{{
		Digest: childDigest,
		Kind:   ifaces.KindBlob,
	}}, "registry.example.com", "repo/image"); err != nil {
		t.Fatalf("PrefetchManifestChildren: %v", err)
	}

	coord.mu.Lock()
	calls := len(coord.calls)
	coord.mu.Unlock()

	if calls != chairs.SeedCount {
		t.Fatalf("regular chair calls = %d, want %d", calls, chairs.SeedCount)
	}
}

func TestChairPrefetchBoundsConcurrentGroups(t *testing.T) {
	manifestDigest := digest.MustParse("sha256:edededededededededededededededededededededededededededededededed")
	childDigest := digest.MustParse("sha256:cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd")
	snapshot := fullChairSnapshot(5)
	coord := &boundedChairCoordStub{
		release: make(chan struct{}),
		started: make(chan struct{}, chairs.SeedCount),
	}
	resolver := coldstart.NewChairResolver(coldstart.ChairOptions{
		Chairs:                      &chairSnapshotStub{snapshot: snapshot},
		Discovery:                   &stubDisco{},
		PeerMetadata:                &peerMetadataStub{},
		Coord:                       coord,
		Inflight:                    inflight.New(inflight.DefaultStalls(), nil),
		SelfPeerID:                  "self",
		CurrentEpoch:                func() int64 { return 5 },
		ChairCount:                  chairs.Count,
		SeedCount:                   chairs.SeedCount,
		PrefetchMaxConcurrentGroups: 2,
	})

	done := make(chan error, 1)
	go func() {
		done <- resolver.PrefetchStreamingManifestChildren(context.Background(), manifestDigest, []coldstart.ChildDigest{{
			Digest: childDigest,
			Kind:   ifaces.KindBlob,
		}}, "registry.example.com", "repo/image")
	}()

	for range 2 {
		select {
		case <-coord.started:
		case <-time.After(time.Second):
			t.Fatal("timed out waiting for bounded prefetch groups")
		}
	}

	if got := coord.maximum.Load(); got != 2 {
		t.Fatalf("maximum concurrent groups = %d, want 2", got)
	}

	close(coord.release)

	if err := <-done; err != nil {
		t.Fatalf("PrefetchStreamingManifestChildren: %v", err)
	}

	if got := coord.maximum.Load(); got > 2 {
		t.Fatalf("maximum concurrent groups = %d, want <= 2", got)
	}
}

func TestChairResolverRefreshesStaleChairBeforeUsingBackup(t *testing.T) {
	d := digest.MustParse("sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd")
	snapshot := fullChairSnapshot(8)
	ranked := chairs.Rank(snapshot, d, chairs.DefaultCount)
	cache := &chairSnapshotStub{snapshot: snapshot}
	coord := &chairCoordStub{staleFirst: map[uint64]bool{uint64(ranked[0].ID): true}}
	resolver := newTestChairResolver(cache, coord, &stubDisco{
		providers: [][]ifaces.Provider{{{NodeID: "seed", Addr: "seed:5001"}}},
	})

	if _, err := resolver.Resolve(context.Background(), d, ifaces.KindBlob, "registry.example.com", "repo/image", 0); err != nil {
		t.Fatalf("Resolve: %v", err)
	}

	cache.mu.Lock()
	defer cache.mu.Unlock()

	if len(cache.refreshes) != 1 || cache.refreshes[0] != ranked[0].ID {
		t.Fatalf("refreshes = %v, want [%s]", cache.refreshes, ranked[0].ID.Name())
	}

	coord.mu.Lock()
	defer coord.mu.Unlock()

	if len(coord.calls) != chairs.SeedCount+1 {
		t.Fatalf("chair calls = %d, want %d", len(coord.calls), chairs.SeedCount+1)
	}

	var generations []int64

	for _, call := range coord.calls {
		if call.ChairID == uint64(ranked[0].ID) {
			generations = append(generations, call.Generation)
		}
	}

	if len(generations) != 2 || generations[1] != generations[0]+1 {
		t.Fatalf("retry generations = %v, want consecutive pair", generations)
	}
}

func TestChairResolverTrustedFailureShortCircuits(t *testing.T) {
	d := digest.MustParse("sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff")
	snapshot := fullChairSnapshot(8)
	ranked := chairs.Rank(snapshot, d, chairs.DefaultCount)
	coord := &chairCoordStub{outcomes: map[uint64]ifaces.PleasePullOutcome{
		uint64(ranked[0].ID): {
			Outcome:      ifaces.PleasePullRecentlyFailed,
			FailureClass: ifaces.FailureNotFound,
		},
	}}
	resolver := newTestChairResolver(&chairSnapshotStub{snapshot: snapshot}, coord, &stubDisco{})

	_, err := resolver.Resolve(context.Background(), d, ifaces.KindManifest, "registry.example.com", "repo/image", 0)
	if !errors.Is(err, coldstart.ErrFailureShortCircuit) {
		t.Fatalf("Resolve error = %v, want ErrFailureShortCircuit", err)
	}
}

func TestChairResolverUsesBackupAfterAcceptedPullNeverAdvertises(t *testing.T) {
	d := digest.MustParse("sha256:abababababababababababababababababababababababababababababababab")
	snapshot := fullChairSnapshot(8)
	ranked := chairs.Rank(snapshot, d, chairs.DefaultCount)

	primary := make(map[uint64]struct{}, chairs.SeedCount)
	for _, chair := range ranked[:chairs.SeedCount] {
		primary[uint64(chair.ID)] = struct{}{}
	}

	discovery := &backupDiscovery{}
	coord := &chairCoordStub{onCall: func(assignment ifaces.ChairAssignment) {
		if _, isPrimary := primary[assignment.ChairID]; !isPrimary {
			discovery.ready.Store(true)
		}
	}}
	resolver := newTestChairResolver(&chairSnapshotStub{snapshot: snapshot}, coord, discovery)

	resolution, err := resolver.Resolve(context.Background(), d, ifaces.KindManifest, "registry.example.com", "repo/image", 0)
	if err != nil {
		t.Fatalf("Resolve: %v", err)
	}

	if len(resolution.Providers) != 1 || resolution.Providers[0].NodeID != "backup" {
		t.Fatalf("providers = %+v, want backup provider", resolution.Providers)
	}

	coord.mu.Lock()
	defer coord.mu.Unlock()

	usedBackup := false

	for _, call := range coord.calls {
		if _, isPrimary := primary[call.ChairID]; !isPrimary {
			usedBackup = true
			break
		}
	}

	if !usedBackup {
		t.Fatal("resolver did not activate an ordered backup after DHT timeout")
	}
}

// afterCoordCallsDiscovery publishes a provider only once the coordinator has
// been called at least min times, which models a seed that is still fetching
// when the first poll window expires.
type afterCoordCallsDiscovery struct {
	coord *chairCoordStub
	min   int
}

func (d *afterCoordCallsDiscovery) FindProviders(context.Context, digest.Digest) ([]ifaces.Provider, error) {
	d.coord.mu.Lock()
	calls := len(d.coord.calls)
	d.coord.mu.Unlock()

	if calls >= d.min {
		return []ifaces.Provider{{NodeID: "seed", Addr: "seed:5001"}}, nil
	}

	return nil, nil
}

func (*afterCoordCallsDiscovery) Health() float64 { return 1 }

func TestChairResolverWaitsWhileSeedsAreStillPulling(t *testing.T) {
	d := digest.MustParse("sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
	snapshot := fullChairSnapshot(8)
	ranked := chairs.Rank(snapshot, d, chairs.DefaultCount)
	coord := &chairCoordStub{}
	resolver := newTestChairResolver(&chairSnapshotStub{snapshot: snapshot}, coord,
		&afterCoordCallsDiscovery{coord: coord, min: chairs.SeedCount * 3})

	if _, err := resolver.Resolve(context.Background(), d, ifaces.KindBlob, "registry.example.com", "repo/image", 0); err != nil {
		t.Fatalf("Resolve: %v", err)
	}

	seeds := make(map[uint64]struct{}, chairs.SeedCount)
	for _, chair := range ranked[:chairs.SeedCount] {
		seeds[uint64(chair.ID)] = struct{}{}
	}

	coord.mu.Lock()
	defer coord.mu.Unlock()

	for _, call := range coord.calls {
		if _, ok := seeds[call.ChairID]; !ok {
			t.Fatalf("recruited backup chair %d while the seed cohort was still pulling", call.ChairID)
		}
	}
}

type cappedChairDiscovery struct {
	*fakes.DHT
}

func (d cappedChairDiscovery) FindProviders(ctx context.Context, ref digest.Digest) ([]ifaces.Provider, error) {
	providers, err := d.DHT.FindProviders(ctx, ref)
	return providers[:min(20, len(providers))], err
}

func TestChairResolverFindsFreshProviderBeyondTwentyStale(t *testing.T) {
	d := digest.MustParse("sha256:1414141414141414141414141414141414141414141414141414141414141414")
	discovery := cappedChairDiscovery{fakes.NewDHT()}
	metadata := &peerMetadataStub{failures: map[string]error{}}
	providers := make([]ifaces.Provider, 0, 26)

	for i := range 25 {
		addr := fmt.Sprintf("stale-%d:5001", i)
		providers = append(providers, ifaces.Provider{NodeID: ifaces.NodeID(addr), Addr: addr})
		metadata.failures[addr] = &ifaces.ErrNotFound{Digest: d}
	}

	fresh := ifaces.Provider{NodeID: "fresh", Addr: "fresh:5001"}
	discovery.Inject(d, append(providers, fresh)...)
	resolver := newTestChairResolverWithMetadata(
		&chairSnapshotStub{snapshot: fullChairSnapshot(8)},
		&chairCoordStub{}, discovery, metadata,
	)

	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()

	result, err := resolver.Resolve(ctx, d, ifaces.KindBlob, "registry.example.com", "repo/image", 0)
	if err != nil {
		t.Fatal(err)
	}

	if len(result.Providers) != 1 || result.Providers[0] != fresh {
		t.Fatalf("providers = %+v, want fresh peer", result.Providers)
	}

	if find, stream := discovery.LookupCalls(); find != 0 || stream != 1 {
		t.Fatalf("lookups find/stream = %d/%d, want 0/1", find, stream)
	}
}

func TestChairResolverIgnoresStaleProviderUntilFreshProviderAppears(t *testing.T) {
	d := digest.MustParse("sha256:1212121212121212121212121212121212121212121212121212121212121212")
	stale := ifaces.Provider{NodeID: "stale", Addr: "stale:5001"}
	fresh := ifaces.Provider{NodeID: "fresh", Addr: "fresh:5001"}
	metadata := &peerMetadataStub{failures: map[string]error{stale.Addr: errors.New("unreachable")}}
	resolver := newTestChairResolverWithMetadata(
		&chairSnapshotStub{snapshot: fullChairSnapshot(8)},
		&chairCoordStub{},
		&stubDisco{providers: [][]ifaces.Provider{{stale}, {stale}, {fresh}}},
		metadata,
	)

	resolution, err := resolver.Resolve(context.Background(), d, ifaces.KindBlob, "registry.example.com", "repo/image", 0)
	if err != nil {
		t.Fatalf("Resolve: %v", err)
	}

	if len(resolution.Providers) != 1 || resolution.Providers[0] != fresh {
		t.Fatalf("providers = %+v, want fresh provider", resolution.Providers)
	}

	if calls := metadata.callCount(stale.Addr); calls != 1 {
		t.Fatalf("stale provider HEAD calls = %d, want 1", calls)
	}

	if calls := metadata.callCount(fresh.Addr); calls != 1 {
		t.Fatalf("fresh provider HEAD calls = %d, want 1", calls)
	}
}

func TestChairResolverReprobesAcceptedChairAfterProgressRecheck(t *testing.T) {
	d := digest.MustParse("sha256:1313131313131313131313131313131313131313131313131313131313131313")
	snapshot := fullChairSnapshot(8)
	chair := chairs.Rank(snapshot, d, chairs.DefaultCount)[0]
	provider := ifaces.Provider{NodeID: chair.Holder.PeerID, Addr: chair.Holder.TransferAddr}
	metadata := &peerMetadataStub{failureSequences: map[string][]error{
		provider.Addr: {errors.New("not available yet"), nil},
	}}
	resolver := newTestChairResolverWithMetadata(
		&chairSnapshotStub{snapshot: snapshot},
		&chairCoordStub{},
		&stubDisco{providers: [][]ifaces.Provider{{provider}}},
		metadata,
	)

	resolution, err := resolver.Resolve(context.Background(), d, ifaces.KindBlob, "registry.example.com", "repo/image", 0)
	if err != nil {
		t.Fatalf("Resolve: %v", err)
	}

	if len(resolution.Providers) != 1 || resolution.Providers[0] != provider {
		t.Fatalf("providers = %+v, want accepted chair provider", resolution.Providers)
	}

	if calls := metadata.callCount(provider.Addr); calls != 2 {
		t.Fatalf("accepted chair HEAD calls = %d, want 2", calls)
	}
}

// The round-trip timer separates a deadline from slow transport: a chair that
// never replies inside QueryTimeout must be recorded as "deadline", not folded
// in with clean replies.
func TestChairResolverTimesChairCallsByOutcome(t *testing.T) {
	d := digest.MustParse("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
	snapshot := fullChairSnapshot(8)
	ranked := chairs.Rank(snapshot, d, chairs.DefaultCount)

	// The top-ranked chair reports a deadline; the rest answer at once.
	slow := uint64(ranked[0].ID)
	coord := &chairCoordStub{fail: map[uint64]error{slow: context.DeadlineExceeded}}

	outcomes := map[string]int{}

	var mu sync.Mutex

	resolver := coldstart.NewChairResolver(coldstart.ChairOptions{
		Chairs:       &chairSnapshotStub{snapshot: snapshot},
		Discovery:    &afterCoordCallsDiscovery{coord: coord, min: 0},
		PeerMetadata: &peerMetadataStub{},
		Coord:        coord,
		Inflight: inflight.New(inflight.Stalls{
			ManifestConfig:   20 * time.Millisecond,
			LayerFloor:       20 * time.Millisecond,
			LayerBytesPerSec: 1,
			LayerMultiplier:  1,
		}, nil),
		SelfPeerID:   "self",
		CurrentEpoch: func() int64 { return 8 },
		QueryTimeout: 20 * time.Millisecond,
		APITimeout:   20 * time.Millisecond,
		PollLayer:    time.Millisecond,
		SeedCount:    chairs.SeedCount,
		OnChairCall: func(_, outcome string, seconds float64) {
			mu.Lock()
			defer mu.Unlock()

			outcomes[outcome]++

			if seconds < 0 {
				t.Errorf("negative duration %v", seconds)
			}
		},
	})

	if _, err := resolver.Resolve(context.Background(), d, ifaces.KindBlob, "registry.example.com", "repo/image", 0); err != nil {
		t.Fatalf("Resolve: %v", err)
	}

	mu.Lock()
	defer mu.Unlock()

	if outcomes["deadline"] == 0 {
		t.Fatalf("no deadline outcome recorded, got %v", outcomes)
	}

	if outcomes["ok"] == 0 {
		t.Fatalf("no ok outcome recorded, got %v", outcomes)
	}
}

// A cohort that only partly answers must not pull extra chairs in. The chairs
// that did not reply have usually started the pull anyway, so topping the
// cohort back up to SeedCount just puts more nodes on the origin for a layer
// the top of the ranking is already fetching.
func TestChairResolverKeepsPartialSeedCohort(t *testing.T) {
	d := digest.MustParse("sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
	snapshot := fullChairSnapshot(8)
	ranked := chairs.Rank(snapshot, d, chairs.DefaultCount)

	// Five of the top eight never produce a usable reply.
	failing := make(map[uint64]error, 5)
	for _, chair := range ranked[:5] {
		failing[uint64(chair.ID)] = errors.New("stream reset")
	}

	coord := &chairCoordStub{fail: failing}

	var gotContacted, gotAccepted int

	dispatch := map[string]int{}

	resolver := coldstart.NewChairResolver(coldstart.ChairOptions{
		Chairs:       &chairSnapshotStub{snapshot: snapshot},
		Discovery:    &afterCoordCallsDiscovery{coord: coord, min: 0},
		PeerMetadata: &peerMetadataStub{},
		Coord:        coord,
		Inflight: inflight.New(inflight.Stalls{
			ManifestConfig:   20 * time.Millisecond,
			LayerFloor:       20 * time.Millisecond,
			LayerBytesPerSec: 1,
			LayerMultiplier:  1,
		}, nil),
		SelfPeerID:   "self",
		CurrentEpoch: func() int64 { return 8 },
		QueryTimeout: time.Second,
		PollLayer:    time.Millisecond,
		SeedCount:    chairs.SeedCount,
		OnSeedRecruit: func(_ string, _, contacted, accepted int) {
			gotContacted, gotAccepted = contacted, accepted
		},
		OnChairDispatch: func(_, reason string) { dispatch[reason]++ },
	})

	if _, err := resolver.Resolve(context.Background(), d, ifaces.KindBlob, "registry.example.com", "repo/image", 0); err != nil {
		t.Fatalf("Resolve: %v", err)
	}

	if gotContacted != chairs.SeedCount {
		t.Fatalf("contacted = %d, want %d (must not walk past the seed cohort)", gotContacted, chairs.SeedCount)
	}

	if gotAccepted != 3 {
		t.Fatalf("accepted = %d, want 3", gotAccepted)
	}

	if dispatch["rpc_error"] != 5 {
		t.Fatalf("rpc_error dispatches = %d, want 5", dispatch["rpc_error"])
	}

	if dispatch["accepted"] != 3 {
		t.Fatalf("accepted dispatches = %d, want 3", dispatch["accepted"])
	}
}

// A declining cohort accepts nothing, so the resolver does move down the
// ranking; that is the fallback the partial-cohort case must not trigger.
func TestChairResolverReportsSeedRecruitmentDepth(t *testing.T) {
	d := digest.MustParse("sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd")
	snapshot := fullChairSnapshot(8)
	ranked := chairs.Rank(snapshot, d, chairs.DefaultCount)

	declining := make(map[uint64]ifaces.PleasePullOutcome, chairs.SeedCount)
	for _, chair := range ranked[:chairs.SeedCount] {
		declining[uint64(chair.ID)] = ifaces.PleasePullOutcome{Outcome: ifaces.PleasePullUnspecified}
	}

	coord := &chairCoordStub{outcomes: declining}

	var gotSelectable, gotContacted, gotAccepted int

	resolver := coldstart.NewChairResolver(coldstart.ChairOptions{
		Chairs:       &chairSnapshotStub{snapshot: snapshot},
		Discovery:    &afterCoordCallsDiscovery{coord: coord, min: 0},
		PeerMetadata: &peerMetadataStub{},
		Coord:        coord,
		Inflight: inflight.New(inflight.Stalls{
			ManifestConfig:   20 * time.Millisecond,
			LayerFloor:       20 * time.Millisecond,
			LayerBytesPerSec: 1,
			LayerMultiplier:  1,
		}, nil),
		SelfPeerID:   "self",
		CurrentEpoch: func() int64 { return 8 },
		QueryTimeout: time.Second,
		PollLayer:    time.Millisecond,
		SeedCount:    chairs.SeedCount,
		OnSeedRecruit: func(_ string, selectable, contacted, accepted int) {
			gotSelectable, gotContacted, gotAccepted = selectable, contacted, accepted
		},
	})

	if _, err := resolver.Resolve(context.Background(), d, ifaces.KindBlob, "registry.example.com", "repo/image", 0); err != nil {
		t.Fatalf("Resolve: %v", err)
	}

	if gotSelectable != len(ranked) {
		t.Fatalf("selectable = %d, want %d", gotSelectable, len(ranked))
	}

	if gotContacted != 2*chairs.SeedCount {
		t.Fatalf("contacted = %d, want %d", gotContacted, 2*chairs.SeedCount)
	}

	if gotAccepted != chairs.SeedCount {
		t.Fatalf("accepted = %d, want %d", gotAccepted, chairs.SeedCount)
	}
}

func newTestChairResolver(cache coldstart.ChairSnapshotCache, coord ifaces.ChairCoordinator, discovery coldstart.Discovery) *coldstart.ChairResolver {
	return newTestChairResolverWithMetadata(cache, coord, discovery, &peerMetadataStub{})
}

func newTestChairResolverWithMetadata(cache coldstart.ChairSnapshotCache, coord ifaces.ChairCoordinator, discovery coldstart.Discovery, metadata ifaces.PeerMetadataDialer) *coldstart.ChairResolver {
	return coldstart.NewChairResolver(coldstart.ChairOptions{
		Chairs:       cache,
		Discovery:    discovery,
		PeerMetadata: metadata,
		Coord:        coord,
		Inflight: inflight.New(inflight.Stalls{
			ManifestConfig:   20 * time.Millisecond,
			LayerFloor:       20 * time.Millisecond,
			LayerBytesPerSec: 1,
			LayerMultiplier:  1,
		}, nil),
		SelfPeerID:   "self",
		CurrentEpoch: func() int64 { return 8 },
		QueryTimeout: time.Second,
		PollLayer:    time.Millisecond,
		SeedCount:    chairs.SeedCount,
	})
}

func fullChairSnapshot(epoch int64) chairs.Snapshot {
	snapshot := chairs.Snapshot{Epoch: epoch}
	for index := range chairs.DefaultCount {
		snapshot.Chairs = append(snapshot.Chairs, chairs.Chair{
			ID: chairs.ID(index),
			Holder: chairs.Holder{
				PeerID:       ifaces.NodeID(fmt.Sprintf("peer-%02d", index)),
				P2PAddrs:     []string{fmt.Sprintf("/ip4/10.0.0.%d/tcp/4001/p2p/peer-%02d", index+1, index)},
				TransferAddr: fmt.Sprintf("10.0.0.%d:5001", index+1),
			},
			Generation:      1,
			AssignmentEpoch: epoch,
		})
	}

	return snapshot
}
