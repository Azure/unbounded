# Racer node pools: full-mesh pools with direct links

## Summary

A `ClusterCache` can name a set of nodes with `spec.nodeSelector`. Only those nodes store, serve,
and read that cache. Each set of nodes is a pool. Every pool is a full mesh of at most 256 nodes:
each member links directly to every other member, and every read reaches its owner in one link.
A node's peers are the union of its pools. There are no relays.

This replaced mesh v2, which split pools larger than 256 nodes into columns with delegates and
reached owners in up to 2 links (3 after a failure) through relays, with hop proofs, detours, and
hot-page helper trees. Direct links remove all of that. The change is a cold cutover: peer wire
version 6, no mixed-version support.

The Racer dataplane still runs as one DaemonSet. Nodes rebuild their peers from each publication.

## What we optimize

In order:

1. **One link per read.** A reader fetches each page directly from an owner. Nothing copies a page
   on the way.
2. **RDMA links.** Each device allows at most 256 queue pairs (`RDMA_PEERS`). Pools on the same
   node share them. Selector pools come first.
3. **Bounded peers.** A pool of `k` nodes gives each member `k - 1` peers, at most 255.

## API

`ClusterCacheSpec.nodeSelector` is an optional `metav1.LabelSelector`.

- Unset or empty: the cache uses the default pool, which is every member.
- Set: the cache uses the members whose Node labels match.
- It can change at any time. There is no migration. Pages move to the new pool's owners, and
  readers fill them again from origin.
- There is no status field.

## Pools

- The primary evaluates each cache's selector against Node labels of current members.
- Caches with the same canonical selector share a pool. The pool ID is `default` for the
  default pool, and `sel-` plus the first 32 hex digits of SHA-256 of the canonical selector
  JSON otherwise. The canonical form sorts `matchLabels` keys, sorts expressions by key, then
  operator, then values, and sorts each value list.
- A cache with an invalid selector is left out of the catalog. Other caches are not affected.
- Only pools that some cache uses are published.
- Pool rank orders pools for RDMA: `(selector ? 1 : 0) << 32 | max cache priority in the pool`.
  Higher wins.
- A pool can be empty. Its caches then have no owners, and reads fail with `Unavailable`.

## Pool size limit

A pool holds at most 256 Racer nodes (`FULL_MESH_MAX`), meaning Nodes that run a Racer dataplane.
The default pool holds every member, so a cluster with more than 256 Racer nodes needs selectors.

- The primary computes each pool's members and leaves the caches of a pool over the limit out of
  the publication, as it does for an invalid selector, and logs `ClusterCache <name> left out`.
- The operator counts the selected Nodes that run a Racer dataplane Pod and reports `PoolTooLarge`
  on its `RacerReady` condition. A CRD rule cannot express the limit because it depends on Node
  labels.
- A dataplane that receives a publication with a larger pool rejects the publication and logs
  `stage=membership error=pool-too-large`. It never truncates a pool.

## Links and routes

Two members are linked when they share a pool. A route is the direct link `[from, to]`, or
`[from]` to itself. A link that is down (an open circuit, a silent peer, or peer admission) fails
the route at once with `Unavailable`. Nothing routes around it: the reader moves on to the page's
next owner or to the origin. Members that share no pool do not exchange pages.

Routing is synchronous: no search, no route cache, no search slots. Link health records of former
neighbors are dropped once per membership version.

## RDMA and TCP

Every edge is a TCP edge. Some edges are also RDMA edges.

- An edge can use RDMA if both ends have the same nonempty Site and share a rail.
- Each edge gets a rank. Both ends compute the same rank from the publication:
  1. the highest rank of a pool that has the edge,
  2. a symmetric hash of the two IDs: `H("/mesh/v2/edge\0", min(id), max(id))`.
- Each node takes its 256 best ranked RDMA capable edges (`RDMA_PEERS`).
- An edge uses RDMA only if both ends took it. The responder refuses other link setups. The
  initiator never asks. The page then goes over TCP. Each page body delivered this way counts in metrics as overflow.

A pool of 256 nodes fits within 256 RDMA peers. A node in several pools may have more RDMA
capable edges than that; the lower ranked ones use TCP.

TCP limits cover the local peer count. Link health capacity, the peer admission key limit,
and the HTTP pool endpoint limit (plus 64 for origins and sockets) are fixed at 4,096, well
above the 255 peers of one pool. All three create entries only when traffic needs them and
drop idle ones, so a large limit costs nothing until it is used.

Outbound connection slots stay at a quarter of `client_connections` per worker. They bound
open sockets, not peers: a worker connects only to peers it is talking to right now, which
in-flight limits keep well below the degree. When slots run out, the pool closes idle
connections and retries, so a node with more peers than slots reconnects more often but does
not fail. Holding one socket per peer per worker would need degree times workers file
descriptors.

Inbound peer connections (`RACER_PEER_CONNECTIONS_PER_WORKER`, default 2,048) bound the
fan-in. Each remote worker keeps at most `RACER_NEIGHBOR_CONNECTIONS_PER_WORKER` (default 8)
connections to one neighbor, and at most its outbound slots (default 64) in total. In a
256 member full mesh the worst case is 255 neighbors x 8 = 2,040 connections per remote worker
count, which fits the default 2,048 per local worker when nodes run the same number of
workers. Nodes with more workers than their peers, or a node in several pools, can exceed
it. The listener then answers new connections with an overload head
and the sender asks elsewhere, so this costs retries, not failures. Raise
`RACER_PEER_CONNECTIONS` (and the `nofile` limit it needs) if such nodes report overloads.

## Hot keys

An owner sheds readers of a hot page with an authenticated `Overloaded` once it streams the threshold
number of bodies of that page (2, or 32 for 1 MiB pages), and only past `hot_page_exempt_bodies`
for members of its own pool, which is every requester now. An owner never sheds another owner.
A shed reader goes back to the page's other owners, which wait or serve it once the burst
drains. There are no helpers: with direct links, a helper would only add a copy.

## Prefetch

Prefetch (`designs/racer-prefetch.md`) follows the cache's pool, like reads:

- Owners are ranked within the pool, so prefetch fills land on pool members only.
- Only pool members accept tickets. Since client sockets are bound only on pool members, a
  client reaches a member. A non-member answers `PUT` with `503 unavailable` and peer prefetch
  operations with `StaleMembership`.
- When a node leaves the pool, its tickets for the cache are canceled with `cache_removed`.
  Pages whose owner left the pool are queued again, even if the owner is still a cluster member.
- Prefetch peer operations carry no page body, so hot-page shedding does not apply to them.
  Readers of a prefetched page reach its owners and are shed as usual.

## Clients and origins

- The dataplane binds a cache's client and origin sockets only on members of the cache's pool.
  When a node leaves a pool, it unbinds the sockets.
- The admission webhook looks up the `ClusterCache` named by `racer.unbounded-cloud.io/client-cache`.
  It rejects unknown caches. It adds required node affinity from the selector, so client pods
  schedule only on pool nodes. A pod with `spec.nodeName` bypasses the scheduler, so the webhook
  GETs that Node and rejects the pod unless it matches the selector (503 if the GET fails).
- The operator adds the selector to the origin DaemonSet's node affinity.

## Control wire v2

- `SCHEMA_VERSION = 2`. Version 1 publications are rejected.
- No pool has more than 256 members.
- A publication has `pools`: `{ id, rank, members, caches }`.
  - `members` is a sorted list of indexes into the publication's member list. It is left out for
    the default pool, which means every member.
  - `caches` lists the cache IDs that use the pool. Each cache is in exactly one pool.
- The membership version hash covers members and pools. Moving a cache to another pool, or
  changing a pool's members, publishes a new membership version.

## Dataplane

- `topology::Membership` holds pools; each pool is a sorted member list. Pools with equal members
  share one list.
- Placement is per pool: one `topology::Placement` per pool per worker. The memory budget is
  split evenly. The page key is unchanged (cache ID, object key, page).
  A selector pool ranks over a placement-only membership of its members. A cache that no pool
  lists uses every member.
- `Membership::route` returns the direct link. The exchange sends the request to the
  authenticated receiver, which is always the destination, and does not compute the route again.

## Peer wire

Peer wire version 4 carried direct exchanges only; version 5 dropped provider selections and
copy offers; version 6 authenticates every post-handshake head with the session MAC instead of
per-head Ed25519 proofs. The authenticated request names the destination,
request and attempt IDs, membership version, origin-attempt ceiling, and deadline; it no longer
carries `racer-route-visited` or `racer-route-links`. An envelope carries one proof and no
`racer-hop-N` fields, and a response names the two-node path from requester to responder.

## Rollout

Cold cutover. Stop every Racer pod, roll out the new image, then start. Mixed versions reject
each other's requests (peer wire version 6).
