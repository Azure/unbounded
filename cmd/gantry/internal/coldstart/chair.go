// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package coldstart

import (
	"context"
	"errors"
	"fmt"
	"hash/fnv"
	"log/slog"
	"math/bits"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/chairs"
	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
	"github.com/Azure/unbounded/cmd/gantry/internal/inflight"
	"github.com/Azure/unbounded/cmd/gantry/internal/providerprobe"
	"github.com/Azure/unbounded/cmd/gantry/internal/registryauth"
)

// maxStillPullingRounds bounds the wait on a cohort that keeps reporting an
// in-flight pull. The cohort covers a chair that dies outright; this covers the
// case where every chair accepts and then stalls without ever advertising.
const maxStillPullingRounds = 3

type ChairSnapshotCache interface {
	Snapshot(ctx context.Context, epoch int64) (chairs.Snapshot, error)
	RefreshChair(ctx context.Context, id chairs.ID) (chairs.Chair, error)
}

type ChairClaimer interface {
	ClaimFailed(ctx context.Context, chair chairs.Chair) (chairs.Chair, bool, error)
}

type ChairOptions struct {
	Chairs                      ChairSnapshotCache
	Discovery                   Discovery
	Coord                       ifaces.ChairCoordinator
	LocalPull                   ifaces.LocalChairPullStarter
	Inflight                    *inflight.Map
	SelfPeerID                  ifaces.NodeID
	CurrentEpoch                func() int64
	InstallHolder               func(chairs.Holder) error
	Claimer                     ChairClaimer
	Logger                      *slog.Logger
	QueryTimeout                time.Duration
	PollManifest                time.Duration
	PollLayer                   time.Duration
	APITimeout                  time.Duration
	ChairCount                  int
	SeedCount                   int
	PrefetchCoordinatorReplicas int
	PrefetchMaxConcurrentGroups int
	PrefetchDispatchJitter      time.Duration
	TrustedFailureClasses       []ifaces.FailureClass
	// PeerMetadata verifies DHT candidates before they can complete polling.
	PeerMetadata ifaces.PeerMetadataDialer
	// OnSeedRecruit reports one completed seed-recruitment pass: how many chairs
	// were selectable, how many were contacted, and how many accepted. contacted
	// above the effective scaled cohort means the resolver moved down the ranking,
	// which widens the set of nodes fetching from origin.
	OnSeedRecruit func(kind string, selectable, contacted, accepted int)
	// OnChairDispatch reports the outcome of one please_pull to one chair.
	// reason is "accepted" or why the chair did not count: "rpc_error" (no
	// usable reply inside QueryTimeout), "recently_failed", "stale_chair", or
	// "declined". Only rpc_error is invisible to the chair itself.
	OnChairDispatch func(kind, reason string)
	// OnChairCall times one please_pull attempt against a remote chair.
	// outcome separates a clean reply from "deadline" (QueryTimeout expired),
	// so a run can tell a binding deadline from slow transport: deadline
	// outcomes pile up at QueryTimeout, transport shows a long ok tail.
	OnChairCall     func(kind, outcome string, seconds float64)
	OnPrefetchBatch func(pullers, digests int)
	OnPrefetchGroup func(target, outcome string)
}

type ChairResolver struct {
	opts ChairOptions
}

func NewChairResolver(opts ChairOptions) *ChairResolver {
	if opts.Chairs == nil {
		panic("coldstart.NewChairResolver: Chairs is required")
	}

	if opts.Discovery == nil {
		panic("coldstart.NewChairResolver: Discovery is required")
	}

	if opts.PeerMetadata == nil {
		panic("coldstart.NewChairResolver: PeerMetadata is required")
	}

	if opts.Coord == nil {
		panic("coldstart.NewChairResolver: Coord is required")
	}

	if opts.Inflight == nil {
		panic("coldstart.NewChairResolver: Inflight is required")
	}

	if opts.CurrentEpoch == nil {
		panic("coldstart.NewChairResolver: CurrentEpoch is required")
	}

	if opts.Logger == nil {
		opts.Logger = slog.Default()
	}

	if opts.QueryTimeout <= 0 {
		opts.QueryTimeout = 2 * time.Second
	}

	if opts.PollManifest <= 0 {
		opts.PollManifest = 200 * time.Millisecond
	}

	if opts.PollLayer <= 0 {
		opts.PollLayer = time.Second
	}

	if opts.SeedCount <= 0 {
		opts.SeedCount = chairs.SeedCount
	}

	if opts.ChairCount <= 0 {
		opts.ChairCount = chairs.DefaultCount
	}

	if opts.APITimeout <= 0 {
		opts.APITimeout = 5 * time.Second
	}

	if opts.PrefetchMaxConcurrentGroups <= 0 {
		opts.PrefetchMaxConcurrentGroups = 64
	}

	if len(opts.TrustedFailureClasses) == 0 {
		opts.TrustedFailureClasses = []ifaces.FailureClass{
			ifaces.FailureAuth,
			ifaces.FailureNotFound,
			ifaces.FailureRateLimited,
		}
	}

	opts.Logger = opts.Logger.With(slog.String("subsystem", "chair-coldstart"))

	return &ChairResolver{opts: opts}
}

func (r *ChairResolver) Resolve(ctx context.Context, d digest.Digest, kind ifaces.OriginRefKind, registry, repository string, expectedSize int64) (*Resolution, error) {
	apiCtx, cancel := context.WithTimeout(ctx, r.opts.APITimeout)
	snapshot, err := r.opts.Chairs.Snapshot(apiCtx, r.opts.CurrentEpoch())

	cancel()

	if err != nil {
		return nil, err
	}

	ranked := chairs.Rank(snapshot, d, r.opts.ChairCount)

	seedCount := r.seedCount(len(ranked))
	if seedCount == 0 {
		return nil, ErrExhausted
	}

	trustedFailureClasses := r.opts.TrustedFailureClasses
	if registryauth.Authorization(ctx) != "" {
		trustedFailureClasses = withoutFailureClasses(trustedFailureClasses,
			ifaces.FailureAuth,
			ifaces.FailureNotFound,
			ifaces.FailureRateLimited,
		)
	}

	accepted := make([]chairs.Chair, 0, seedCount)
	attemptedProviders := providerprobe.Attempted{}
	sawTransientFailure := false

	// Recruit the seed cohort in one pass. A chair that does not answer inside
	// QueryTimeout has still usually started the pull, so walking deeper to
	// collect SeedCount acceptances conscripts extra nodes into fetching a layer
	// the top of the ranking is already fetching. Partial acceptance is enough:
	// the pull is under way, and pollDHT below waits for it. Only a cohort that
	// accepts nothing justifies moving down the ranking.
	next := 0
	for len(accepted) == 0 && next < len(ranked) {
		end := next + seedCount
		if end > len(ranked) {
			end = len(ranked)
		}

		result := r.dispatchChairs(ctx, ranked[next:end], registry, repository, kind, []digest.Digest{d}, trustedFailureClasses)
		if result.trustedFailure {
			return nil, ErrFailureShortCircuit
		}

		sawTransientFailure = sawTransientFailure || result.transientFailure
		accepted = append(accepted, result.accepted...)

		next = end
	}

	if r.opts.OnSeedRecruit != nil {
		r.opts.OnSeedRecruit(kind.MetricLabel(), len(ranked), next, len(accepted))
	}

	if len(accepted) == 0 {
		if sawTransientFailure {
			return nil, ErrCooldownActive
		}

		return nil, ErrExhausted
	}

	patience := 0

	for {
		providers, err := r.pollDHT(ctx, ifaces.OriginRef{
			Registry:   registry,
			Repository: repository,
			Digest:     d,
			Kind:       kind,
		}, expectedSize, attemptedProviders)
		if err == nil {
			return &Resolution{Providers: providers, Outcome: "chair_cold_start"}, nil
		}

		if ctx.Err() != nil {
			return nil, ErrExhausted
		}

		// The accepted pull can fail after replying STARTED. Re-query those
		// chairs once so terminal origin failures short-circuit before the
		// resolver activates an ordered backup cohort.
		recheck := r.dispatchChairs(ctx, accepted, registry, repository, kind, []digest.Digest{d}, trustedFailureClasses)
		if recheck.trustedFailure {
			return nil, ErrFailureShortCircuit
		}

		sawTransientFailure = sawTransientFailure || recheck.transientFailure

		// Work still under way is progress, not a stall. A large layer or a
		// queued job legitimately outlives several poll windows, and recruiting
		// a backup cohort there would add eight more origin fetchers to work
		// that is already running. The caller's context bounds the wait.
		if len(recheck.stillPulling) > 0 {
			accepted = recheck.accepted
			forgetChairProviders(attemptedProviders, accepted)

			continue
		}

		// Nothing reports work in flight. A chair that answered STARTED here had
		// nothing running, so whatever it accepted earlier has ended without
		// publishing; treat that as a stall rather than progress.
		if len(recheck.accepted) > 0 && patience < maxStillPullingRounds {
			patience++
			accepted = recheck.accepted
			forgetChairProviders(attemptedProviders, accepted)

			continue
		}

		if next >= len(ranked) {
			if sawTransientFailure {
				return nil, ErrCooldownActive
			}

			return nil, ErrExhausted
		}

		end := next + seedCount
		if end > len(ranked) {
			end = len(ranked)
		}

		backup := r.dispatchChairs(ctx, ranked[next:end], registry, repository, kind, []digest.Digest{d}, trustedFailureClasses)
		if backup.trustedFailure {
			return nil, ErrFailureShortCircuit
		}

		sawTransientFailure = sawTransientFailure || backup.transientFailure
		accepted = backup.accepted
		patience = 0

		next = end
		for len(accepted) == 0 && next < len(ranked) {
			end = next + seedCount
			if end > len(ranked) {
				end = len(ranked)
			}

			backup = r.dispatchChairs(ctx, ranked[next:end], registry, repository, kind, []digest.Digest{d}, trustedFailureClasses)
			if backup.trustedFailure {
				return nil, ErrFailureShortCircuit
			}

			sawTransientFailure = sawTransientFailure || backup.transientFailure
			accepted = backup.accepted
			next = end
		}

		if len(accepted) == 0 {
			if sawTransientFailure {
				return nil, ErrCooldownActive
			}

			return nil, ErrExhausted
		}
	}
}

type chairDispatchResult struct {
	accepted []chairs.Chair
	// stillPulling is the subset that reported work already under way. On a
	// recheck this is evidence of progress; a chair that instead reports
	// STARTED had nothing in flight, so whatever it accepted earlier is gone.
	stillPulling     []chairs.Chair
	trustedFailure   bool
	transientFailure bool
}

type chairCallResult struct {
	chair    chairs.Chair
	outcomes []ifaces.PleasePullOutcome
	err      error
}

func (r *ChairResolver) dispatchChairs(ctx context.Context, targets []chairs.Chair, registry, repository string, kind ifaces.OriginRefKind, digests []digest.Digest, trustedFailureClasses []ifaces.FailureClass) chairDispatchResult {
	results := make(chan chairCallResult, len(targets))

	var wg sync.WaitGroup

	for _, chair := range targets {
		chair := chair

		wg.Add(1)

		go func() {
			defer wg.Done()

			outcomes, err := r.pullChair(ctx, chair, registry, repository, kind, digests)
			results <- chairCallResult{chair: chair, outcomes: outcomes, err: err}
		}()
	}

	wg.Wait()
	close(results)

	result := chairDispatchResult{accepted: make([]chairs.Chair, 0, len(targets))}

	for call := range results {
		if call.err != nil {
			r.reportDispatch(kind, "rpc_error")

			continue
		}

		accepted := false
		stillPulling := false
		reason := "declined"

		for _, outcome := range call.outcomes {
			switch outcome.Outcome {
			case ifaces.PleasePullStarted:
				accepted = true
			case ifaces.PleasePullAlreadyPulling:
				accepted = true
				stillPulling = true
			case ifaces.PleasePullRecentlyFailed:
				reason = "recently_failed"

				if isTrustedFailureClass(outcome.FailureClass, trustedFailureClasses) {
					result.trustedFailure = true
				} else if outcome.FailureClass == ifaces.FailureTransient {
					result.transientFailure = true
				}
			case ifaces.PleasePullStaleChair:
				reason = "stale_chair"
			}
		}

		if accepted {
			r.reportDispatch(kind, "accepted")

			result.accepted = append(result.accepted, call.chair)

			if stillPulling {
				result.stillPulling = append(result.stillPulling, call.chair)
			}

			continue
		}

		r.reportDispatch(kind, reason)
	}

	return result
}

func (r *ChairResolver) reportDispatch(kind ifaces.OriginRefKind, reason string) {
	if r.opts.OnChairDispatch != nil {
		r.opts.OnChairDispatch(kind.MetricLabel(), reason)
	}
}

// PrefetchManifestChildren dispatches bounded start requests, not completion
// tracking. Failed or stale chairs get one refresh/retry; failed groups return
// ErrPrefetchPartial and require a later prefetch or pull to retry.
func (r *ChairResolver) PrefetchManifestChildren(ctx context.Context, manifestDigest digest.Digest, children []ChildDigest, registry, repository string) error {
	return r.prefetchManifestChildren(ctx, manifestDigest, children, registry, repository, false)
}

// PrefetchStreamingManifestChildren dispatches streaming prefetch through a
// bounded subset of active chair holders, with the same retry limits as
// PrefetchManifestChildren.
func (r *ChairResolver) PrefetchStreamingManifestChildren(ctx context.Context, manifestDigest digest.Digest, children []ChildDigest, registry, repository string) error {
	return r.prefetchManifestChildren(ctx, manifestDigest, children, registry, repository, true)
}

func (r *ChairResolver) prefetchManifestChildren(ctx context.Context, manifestDigest digest.Digest, children []ChildDigest, registry, repository string, streaming bool) error {
	if registry == "" || repository == "" {
		return fmt.Errorf("%w: registry=%q repository=%q", ErrPrefetchInvalid, registry, repository)
	}

	if len(children) == 0 {
		return nil
	}

	apiCtx, cancel := context.WithTimeout(ctx, r.opts.APITimeout)
	snapshot, err := r.opts.Chairs.Snapshot(apiCtx, r.opts.CurrentEpoch())

	cancel()

	if err != nil {
		return err
	}

	rankChairs := chairs.Rank
	if streaming {
		rankChairs = chairs.RankActive

		coordinators := rankChairs(snapshot, manifestDigest, r.opts.ChairCount)
		if !coordinatesChairPrefetch(r.opts.SelfPeerID, coordinators, r.opts.PrefetchCoordinatorReplicas) {
			return nil
		}
	}

	type groupKey struct {
		peer       ifaces.NodeID
		chair      chairs.ID
		generation int64
		epoch      int64
		kind       ifaces.OriginRefKind
	}

	groups := map[groupKey][]digest.Digest{}
	holders := map[groupKey]chairs.Holder{}

	seen := map[digest.Digest]struct{}{}
	for _, child := range children {
		if _, ok := seen[child.Digest]; ok {
			continue
		}

		seen[child.Digest] = struct{}{}

		ranked := rankChairs(snapshot, child.Digest, r.opts.ChairCount)

		seedCount := r.seedCount(len(ranked))
		if seedCount == 0 {
			continue
		}

		for _, chair := range ranked[:seedCount] {
			key := groupKey{
				peer:       chair.Holder.PeerID,
				chair:      chair.ID,
				generation: chair.Generation,
				epoch:      chair.AssignmentEpoch,
				kind:       child.Kind,
			}
			groups[key] = append(groups[key], child.Digest)
			holders[key] = chair.Holder
		}
	}

	keys := make([]groupKey, 0, len(groups))
	for key := range groups {
		keys = append(keys, key)
	}

	sort.Slice(keys, func(i, j int) bool {
		if keys[i].chair != keys[j].chair {
			return keys[i].chair < keys[j].chair
		}

		return keys[i].kind < keys[j].kind
	})

	if streaming {
		dispatchOffset, dispatchDelay := prefetchDispatchPlan(r.opts.SelfPeerID, manifestDigest, len(keys), r.opts.PrefetchDispatchJitter)
		if len(keys) > 1 {
			rotated := append([]groupKey(nil), keys[dispatchOffset:]...)
			keys = append(rotated, keys[:dispatchOffset]...)
		}

		distinctPullers := make(map[ifaces.NodeID]struct{}, len(groups))
		totalDigests := 0

		for key, digests := range groups {
			distinctPullers[key.peer] = struct{}{}
			totalDigests += len(digests)
		}

		if r.opts.OnPrefetchBatch != nil {
			r.opts.OnPrefetchBatch(len(distinctPullers), totalDigests)
		}

		if dispatchDelay > 0 {
			timer := time.NewTimer(dispatchDelay)
			defer timer.Stop()

			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-timer.C:
			}
		}
	}

	var (
		wg          sync.WaitGroup
		failures    atomic.Int32
		remoteSlots chan struct{}
	)
	if streaming && r.opts.PrefetchMaxConcurrentGroups > 0 {
		remoteSlots = make(chan struct{}, r.opts.PrefetchMaxConcurrentGroups)
	}

dispatchRemote:
	for index, key := range keys {
		key := key
		chair := chairs.Chair{
			ID:              key.chair,
			Holder:          holders[key],
			Generation:      key.generation,
			AssignmentEpoch: key.epoch,
		}
		digests := append([]digest.Digest(nil), groups[key]...)

		if remoteSlots != nil {
			select {
			case remoteSlots <- struct{}{}:
			case <-ctx.Done():
				failures.Add(int32(len(keys) - index))

				break dispatchRemote
			}
		}

		wg.Add(1)

		go func() {
			defer wg.Done()

			if remoteSlots != nil {
				defer func() { <-remoteSlots }()
			}

			outcomes, err := r.pullChair(ctx, chair, registry, repository, key.kind, digests)
			if err != nil || !allChairOutcomesAccepted(outcomes) {
				failures.Add(1)

				if streaming && r.opts.OnPrefetchGroup != nil {
					r.opts.OnPrefetchGroup(prefetchTarget(r.opts.SelfPeerID, chair), "error")
				}
			} else if streaming && r.opts.OnPrefetchGroup != nil {
				r.opts.OnPrefetchGroup(prefetchTarget(r.opts.SelfPeerID, chair), "success")
			}
		}()
	}

	wg.Wait()

	if failures.Load() > 0 {
		return fmt.Errorf("%w: %d/%d groups errored", ErrPrefetchPartial, failures.Load(), len(keys))
	}

	return nil
}

func coordinatesChairPrefetch(self ifaces.NodeID, ranked []chairs.Chair, replicas int) bool {
	if replicas <= 0 || replicas >= len(ranked) {
		return true
	}

	for _, chair := range ranked[:replicas] {
		if chair.Holder.PeerID == self {
			return true
		}
	}

	return false
}

func prefetchDispatchPlan(self ifaces.NodeID, manifestDigest digest.Digest, groups int, maxJitter time.Duration) (int, time.Duration) {
	hasher := fnv.New64a()
	_, _ = hasher.Write([]byte(self))
	_, _ = hasher.Write([]byte{0})
	_, _ = hasher.Write([]byte(manifestDigest.String()))
	dispatchHash := hasher.Sum64()

	offset := 0
	if groups > 1 {
		offset = int(dispatchHash % uint64(groups))
	}

	delay := time.Duration(0)
	if maxJitter > 0 {
		delay = time.Duration(dispatchHash % uint64(maxJitter))
	}

	return offset, delay
}

func prefetchTarget(self ifaces.NodeID, chair chairs.Chair) string {
	if chair.Holder.PeerID == self {
		return "local"
	}

	return "remote"
}

func (r *ChairResolver) seedCount(selectable int) int {
	if selectable <= 0 {
		return 0
	}

	seedCount := proportionalSeedCount(selectable, r.opts.SeedCount, r.opts.ChairCount)
	seedCount = min(seedCount, r.opts.SeedCount)

	return min(seedCount, selectable)
}

func proportionalSeedCount(selectable, seedCount, chairCount int) int {
	high, low := bits.Mul64(uint64(selectable), uint64(seedCount))

	quotient, remainder := bits.Div64(high, low, uint64(chairCount))
	if remainder > 0 {
		quotient++
	}

	return int(quotient)
}

func allChairOutcomesAccepted(outcomes []ifaces.PleasePullOutcome) bool {
	if len(outcomes) == 0 {
		return false
	}

	for _, outcome := range outcomes {
		if outcome.Outcome != ifaces.PleasePullStarted && outcome.Outcome != ifaces.PleasePullAlreadyPulling {
			return false
		}
	}

	return true
}

func (r *ChairResolver) pullChair(ctx context.Context, chair chairs.Chair, registry, repository string, kind ifaces.OriginRefKind, digests []digest.Digest) ([]ifaces.PleasePullOutcome, error) {
	outcomes, err := r.pullChairOnce(ctx, chair, registry, repository, kind, digests)
	if err == nil && !containsStaleChair(outcomes) {
		return outcomes, nil
	}

	apiCtx, cancel := context.WithTimeout(ctx, r.opts.APITimeout)
	refreshed, refreshErr := r.opts.Chairs.RefreshChair(apiCtx, chair.ID)

	cancel()

	if refreshErr != nil {
		if err != nil {
			return nil, err
		}

		return outcomes, nil
	}

	if err != nil && r.opts.Claimer != nil && refreshed.Holder.PeerID == chair.Holder.PeerID {
		claimed, ok, claimErr := r.opts.Claimer.ClaimFailed(ctx, refreshed)
		if claimErr != nil {
			return nil, claimErr
		}

		if ok {
			return r.pullChairOnce(ctx, claimed, registry, repository, kind, digests)
		}

		apiCtx, cancel := context.WithTimeout(ctx, r.opts.APITimeout)
		winner, winnerErr := r.opts.Chairs.RefreshChair(apiCtx, chair.ID)

		cancel()

		if winnerErr == nil {
			return r.pullChairOnce(ctx, winner, registry, repository, kind, digests)
		}
	}

	return r.pullChairOnce(ctx, refreshed, registry, repository, kind, digests)
}

func (r *ChairResolver) pullChairOnce(ctx context.Context, chair chairs.Chair, registry, repository string, kind ifaces.OriginRefKind, digests []digest.Digest) ([]ifaces.PleasePullOutcome, error) {
	if r.opts.InstallHolder != nil {
		if err := r.opts.InstallHolder(chair.Holder); err != nil {
			return nil, err
		}
	}

	assignment := ifaces.ChairAssignment{
		ChairID:         uint64(chair.ID),
		Generation:      chair.Generation,
		AssignmentEpoch: chair.AssignmentEpoch,
	}

	callCtx, cancel := context.WithTimeout(ctx, r.opts.QueryTimeout)
	defer cancel()

	if chair.Holder.PeerID == r.opts.SelfPeerID && r.opts.LocalPull != nil {
		return r.opts.LocalPull.StartLocalChairPull(callCtx, registry, repository, kind, digests, assignment)
	}

	start := time.Now()

	outcomes, err := r.opts.Coord.PleasePullChair(callCtx, chair.Holder, registry, repository, kind, digests, assignment)

	if r.opts.OnChairCall != nil {
		r.opts.OnChairCall(kind.MetricLabel(), chairCallOutcome(err), time.Since(start).Seconds())
	}

	if err != nil {
		r.opts.Logger.Debug("coldstart: chair call failed",
			slog.String("chair", chair.ID.Name()),
			slog.String("peer", string(chair.Holder.PeerID)),
			slog.String("outcome", chairCallOutcome(err)),
			slog.Duration("elapsed", time.Since(start)),
			slog.Any("err", err),
		)
	}

	return outcomes, err
}

func chairCallOutcome(err error) string {
	switch {
	case err == nil:
		return "ok"
	case errors.Is(err, context.DeadlineExceeded):
		return "deadline"
	case errors.Is(err, context.Canceled):
		return "canceled"
	}

	// libp2p wraps transport failures in opaque error strings, so the cause is
	// only recoverable by matching text. Anything unmatched stays "error" and is
	// logged so the next run can name it.
	msg := err.Error()

	switch {
	case strings.Contains(msg, "resource limit exceeded"), strings.Contains(msg, "resource scope"):
		return "resource_limit"
	case strings.Contains(msg, "no good addresses"), strings.Contains(msg, "no addresses"):
		return "no_addresses"
	case strings.Contains(msg, "connection refused"):
		return "refused"
	case strings.Contains(msg, "no route to host"), strings.Contains(msg, "unreachable"):
		return "no_route"
	case strings.Contains(msg, "stream reset"), strings.Contains(msg, "connection reset"), strings.Contains(msg, "stream closed"):
		return "reset"
	case strings.Contains(msg, "protocol not supported"), strings.Contains(msg, "protocols not supported"):
		return "protocol"
	case strings.Contains(msg, "connection failed"), strings.Contains(msg, "dial"):
		return "dial"
	case strings.Contains(msg, "EOF"):
		return "eof"
	default:
		return "error"
	}
}

func (r *ChairResolver) pollDHT(ctx context.Context, ref ifaces.OriginRef, expectedSize int64, attempted providerprobe.Attempted) ([]ifaces.Provider, error) {
	interval := r.opts.PollLayer
	if ref.Kind == ifaces.KindManifest {
		interval = r.opts.PollManifest
	}

	deadline := time.Now().Add(r.opts.Inflight.Stalls().ResolveStall(ref.Kind, expectedSize))

	pollCtx, cancel := context.WithDeadline(ctx, deadline)
	defer cancel()

	ticker := time.NewTicker(interval)
	defer ticker.Stop()

	for {
		provider, usable, err := providerprobe.FirstFromDiscovery(pollCtx, r.opts.Discovery, r.opts.PeerMetadata, ref, attempted, 2*time.Second)
		if usable {
			return []ifaces.Provider{provider}, nil
		}

		if err != nil && pollCtx.Err() == nil {
			r.opts.Logger.Debug("coldstart: provider lookup failed",
				slog.String("digest", ref.Digest.String()),
				slog.Any("err", err),
			)
		}

		select {
		case <-pollCtx.Done():
			return nil, ErrExhausted
		case <-ticker.C:
		}
	}
}

func forgetChairProviders(attempted providerprobe.Attempted, chairs []chairs.Chair) {
	for provider := range attempted {
		for _, chair := range chairs {
			if provider.NodeID == chair.Holder.PeerID {
				delete(attempted, provider)
				break
			}
		}
	}
}

func containsStaleChair(outcomes []ifaces.PleasePullOutcome) bool {
	for _, outcome := range outcomes {
		if outcome.Outcome == ifaces.PleasePullStaleChair {
			return true
		}
	}

	return false
}
