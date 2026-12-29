// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package chairs models Gantry's fixed Kubernetes Lease chairs.
package chairs

import (
	"fmt"
	"strconv"
	"strings"
	"time"

	"github.com/Azure/unbounded/cmd/gantry/internal/digest"
	"github.com/Azure/unbounded/cmd/gantry/internal/hrw"
	"github.com/Azure/unbounded/cmd/gantry/internal/ifaces"
)

const (
	DefaultCount = 64
	// Count is retained as the historical default for source compatibility.
	// Runtime chair sizing uses Config.ChairCount.
	Count      = DefaultCount
	SeedCount  = 8
	NamePrefix = "gantry-chair-"
)

type ID int

func (id ID) Name() string {
	return fmt.Sprintf("%s%02d", NamePrefix, id)
}

func ParseName(name string) (ID, error) {
	if !strings.HasPrefix(name, NamePrefix) {
		return 0, fmt.Errorf("chair name %q does not start with %q", name, NamePrefix)
	}

	raw := strings.TrimPrefix(name, NamePrefix)

	n, err := strconv.Atoi(raw)
	if err != nil || n < 0 {
		return 0, fmt.Errorf("invalid chair name %q", name)
	}

	return ID(n), nil
}

type Holder = ifaces.PeerEndpoint

func HolderEmpty(h Holder) bool {
	return h.PeerID == ""
}

type Chair struct {
	ID              ID
	Holder          Holder
	Generation      int64
	AssignmentEpoch int64
	RenewTime       time.Time
	LeaseDuration   time.Duration
	NextHolder      Holder
}

func (c Chair) Occupied() bool {
	return !HolderEmpty(c.Holder)
}

func (c Chair) Selectable() bool {
	return c.Occupied() && len(c.Holder.P2PAddrs) > 0 && c.Holder.TransferAddr != ""
}

func (c Chair) Expired(now time.Time) bool {
	return c.Occupied() && c.LeaseDuration > 0 && !now.Before(c.RenewTime.Add(c.LeaseDuration))
}

func (c Chair) Active(now time.Time) bool {
	return c.Selectable() && !c.Expired(now)
}

// Abandoned reports whether the holder stopped renewing long enough ago to be
// treated as gone. It uses the same threshold as reclamation so a chair leaves
// the selection set exactly when a live node may take it over.
func (c Chair) Abandoned(now time.Time) bool {
	return c.Expired(now)
}

type Snapshot struct {
	Epoch     int64
	Chairs    []Chair
	FetchedAt time.Time
	Stale     bool
}

func (s Snapshot) OccupiedCount() int {
	return s.OccupiedCountWithin(0)
}

func (s Snapshot) OccupiedCountWithin(chairCount int) int {
	count := 0

	for _, chair := range s.Chairs {
		if chairCount > 0 && int(chair.ID) >= chairCount {
			continue
		}

		if chair.Occupied() {
			count++
		}
	}

	return count
}

// usable reports whether a chair may be dialed for work. A stale snapshot is
// replayed cache from an API outage, so its timestamps cannot condemn a holder
// that may well still be renewing.
func (s Snapshot) usable(chair Chair) bool {
	if !chair.Selectable() {
		return false
	}

	if s.Stale || s.FetchedAt.IsZero() {
		return true
	}

	return !chair.Abandoned(s.FetchedAt)
}

func (s Snapshot) AvailableCount() int {
	count := 0

	for _, chair := range s.Chairs {
		if chair.Selectable() && chair.AssignmentEpoch == s.Epoch {
			count++
		}
	}

	return count
}

// SelectableCount includes current holders plus holders from the immediately
// preceding epoch. Epoch transitions are distributed Lease updates, so the
// previous holder remains the valid dial target until its Lease is renewed or
// rotated. Older snapshots returned during an API outage carry their original
// Snapshot.Epoch and remain usable as dial hints.
func (s Snapshot) SelectableCount() int {
	return s.SelectableCountWithin(0)
}

func (s Snapshot) SelectableCountWithin(chairCount int) int {
	count := 0

	for _, chair := range s.Chairs {
		if chairCount > 0 && int(chair.ID) >= chairCount {
			continue
		}

		if chair.Selectable() && (chair.AssignmentEpoch == s.Epoch || chair.AssignmentEpoch == s.Epoch-1) {
			count++
		}
	}

	return count
}

func (s Snapshot) ActiveCountWithin(chairCount int, now time.Time) int {
	count := 0

	for _, chair := range s.Chairs {
		if chairCount > 0 && int(chair.ID) >= chairCount {
			continue
		}

		if chair.Active(now) && (chair.AssignmentEpoch == s.Epoch || chair.AssignmentEpoch == s.Epoch-1) {
			count++
		}
	}

	return count
}

func (s Snapshot) HolderChair(peerID ifaces.NodeID) (Chair, bool) {
	for _, chair := range s.Chairs {
		if chair.Holder.PeerID == peerID {
			return chair, true
		}
	}

	return Chair{}, false
}

func Rank(snapshot Snapshot, d digest.Digest, chairCount int) []Chair {
	return rank(snapshot, d, chairCount, false)
}

// RankActive ranks only chairs whose holder has not expired in a fresh
// snapshot. Streaming convergence uses it to avoid dispatching durable work to
// nodes that have left while regular pulls retain the historical ranking.
func RankActive(snapshot Snapshot, d digest.Digest, chairCount int) []Chair {
	return rank(snapshot, d, chairCount, true)
}

func rank(snapshot Snapshot, d digest.Digest, chairCount int, activeOnly bool) []Chair {
	byName := make(map[string]Chair, len(snapshot.Chairs))
	candidates := make([]ifaces.Node, 0, min(len(snapshot.Chairs), chairCount))

	for _, chair := range snapshot.Chairs {
		if chair.ID < 0 || int(chair.ID) >= chairCount || !chair.Selectable() || activeOnly && !snapshot.usable(chair) {
			continue
		}

		if chair.AssignmentEpoch != snapshot.Epoch && chair.AssignmentEpoch != snapshot.Epoch-1 {
			continue
		}

		name := chair.ID.Name()
		byName[name] = chair
		candidates = append(candidates, ifaces.Node{ID: ifaces.NodeID(name)})
	}

	scored := hrw.TopK(candidates, d, len(candidates))
	ranked := make([]Chair, 0, len(candidates))

	for _, candidate := range scored {
		chair, ok := byName[string(candidate.Node.ID)]
		if !ok {
			continue
		}

		ranked = append(ranked, chair)
	}

	return ranked
}

func CurrentEpoch(now time.Time, rotationPeriod time.Duration) int64 {
	if rotationPeriod <= 0 {
		return 0
	}

	return now.UnixNano() / rotationPeriod.Nanoseconds()
}
