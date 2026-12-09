# Racer: out-of-order fetch, in-order delivery

## Summary

Large reads should move every page of the requested range onto the requesting
node as fast as the cluster allows, in whatever order pages arrive, while the
client still receives pages strictly in order.

Today the dataplane exposes two ordering modes to clients through the
`Racer-Ordered` request header:

- Ordered mode (what the Go SDK always requests) fetches a small window of
  pages (`range_window_pages`, default 4) one page per acquisition and
  delivers them in order. One slow page blocks the pages behind it.
- Unordered mode lets a peer choose which page of the range to send, one page
  per round trip, and only one such selection per object version can run on a
  node at a time. Nothing in the SDK uses it.

Warming, which this document originally also changed, has since been removed
and replaced by prefetch tickets (`designs/racer-prefetch.md`). Prefetch never
gates or delays reads, so this document no longer has warm rules.

This change removes the ordering choice from the client contract. Ordering
terminates at the dataplane: the dataplane always fetches out of order and
always delivers in order.

## Goals

- One read path. Fetch out of order, deliver in order.
- Pages already in local memory or on local disk are served without waiting
  for earlier pages to be fetched.
- Peers may send pages of the requested range in any order, with more than one
  page in flight per peer.
- Pages that arrive ahead of the delivery cursor are buffered in memory. No new
  caching mechanism.

## Non-goals

- Changing page size, page verification, or zero-copy delivery.
- Changing eviction policy.
- Changing how the client grants and releases credits.

## Design

### 1. (Removed) Warm progress

This section described warm job progress. Warming is removed; see
`designs/racer-prefetch.md`.

### 2. (Removed) Holds release individual pages

This section described per-page release from read holds. The hold machinery was
removed as dead code: production never created hard holds, and spill, its only
reader-hold user, had already been removed. Delivered pages return to normal
eviction without a hold release step.

### 3. Per-read fetch job

`read/range_stream.rs` replaces the `Scheduler`/`Demand` machinery and the
ordered/unordered split with one job per read stream.

State: a delivery cursor `next`, and a fetch window of pages starting at
`next`. Each window page is one of `Probing` (memory lookup on its owner),
`Missing`, `Fetching` (direct fill) or `Ready` (page or error).

Window size: at most `range_window_pages` (default 2, maximum 64). Each page
takes its exact client credit (`Window::reserve`) when it enters the window and
is marked issued on delivery. So the window is also limited by unreleased
client credit, and window pages plus delivered, unreleased pages never exceed
the client's credits. This keeps the existing plaintext floor
(`(range_window_pages + 1) * PAGE_BYTES`) valid.

Each poll:

1. Refill the window. A page entering it reserves credit and starts a memory
   probe (`cached_page`). Hits become `Ready`. A miss or a failed probe becomes
   `Missing`.
2. Start a direct fill (`Work::Fetch`, normal Fill) for every `Missing` page
   in the window (at least the head and one more). Fills of one page by
   several reads on a node share the page's flight on its owning worker.
3. Deliver `next` when it is `Ready`, attaching it to the client as before
   (`Delivery::attach`).

Errors: a failed direct fill stays in its slot and ends the stream when it
reaches the head, as before. Pages after it are not admitted, but earlier
holes are still filled so the error can reach the head. The stream's own
cancellation and deadline are always fatal.

Earlier versions also sent `Missing` pages to a peer provider as selection
demands (a provider chose which page of the range to send) and fanned selected
pages out to every read of the version on the node. That was removed: every
window page is filled directly, as sealed and passthrough reads already did.

#### Spill (removed)

Read spill (`RACER_RANGE_SPILL_PAGES`), which parked pages past the window on
local disk under short holds, was removed with `RACER_RETAINED_SEGMENT_PERCENT`.
Reads keep only their memory window.

### 4. (Removed) Peer protocol: several pages in flight per subscription

This section described provider selections with several pages in flight
(`racer-subscription-flights`). Provider selections were removed with peer
protocol version 5: peers only exchange fixed page requests.

### 5. `Racer-Ordered` is removed

- Rust: `ReadKind::Subscription.ordered` and the `racer-ordered` header are
  removed from `racer_wire::object`. The server ignores unknown headers, so an older
  SDK that still sends `Racer-Ordered` keeps working.
- Go: `SubscriptionOptions.Ordered`, the header, its allowlist entries and the
  `ordered` flag on `Sequence` are removed. `Sequence` always enforces order.

Rollout: an older dataplane treats a missing header as unordered, and the new
SDK rejects out-of-order pages. Roll the dataplane before the SDK.

## Testing

- Read job: memory hits in the window are ready without fetching earlier
  pages first; an out-of-order completion is buffered and delivered in order;
  every window page is filled directly.
- Go SDK: `Sequence` rejects out-of-order frames; no `Racer-Ordered` header is
  sent.
