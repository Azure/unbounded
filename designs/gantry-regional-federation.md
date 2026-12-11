# Gantry Regional Cluster Federation

**Status:** Draft for review

## Executive Summary

**Problem:** Gantry eliminates duplicate OCI image pulls *within* a single
Kubernetes cluster, but when multiple clusters in the same Azure region share
one regional Azure Container Registry (ACR) and deploy concurrently, each
cluster runs an independent cold-start pull cohort against ACR (up to 8x per
layer per cluster). That multiplies origin load and triggers regional ACR `429`
throttling.

**Proposal:** Connect small regional rings (`<= 10` clusters) in a **passive,
read-only** two-tier federation so a cluster checks peer clusters for
already-cached image layers before contacting ACR:

- **Cluster isolation stays intact:** Each cluster keeps its existing local P2P
  swarm, DHT, Lease chairs, failure domain, and ACR credentials. No flat
  cross-cluster pod networking is required.
- **Small, unprivileged gateway:** Each cluster deploys an optional 2-3 replica
  `gantry gateway` Deployment behind an Azure Internal Load Balancer or Private
  Link Service.
- **Strictly passive and read-only:** Peer clusters only serve digests they
  already hold (`200` or `404`). Cluster B never pulls from ACR on behalf of
  Cluster A; on a miss, Cluster A pulls directly from ACR using its own local
  credentials.

**Pull Priority (closest to furthest):**
1. Local node cache -> 2. Same-cluster Gantry peers -> 3. Regional peer
   clusters -> 4. Regional ACR.

**Security and Reliability Posture:**
- **Minimal blast radius:** Gateways hold **no `AcrPull` permissions**, no host
  mounts, and no containerd socket access. Local registry credentials never
  cross cluster boundaries.
- **Mutual authentication:** Cross-cluster calls require verified TLS 1.3 and
  Entra ID Workload Identity scoped to a specific ring (revoking a cluster is a
  single Entra App Role change).
- **Fail-open by design:** Any peer outage, timeout (`250ms` probe cap), or
  overload falls back immediately to ACR without stalling rollouts or poisoning
  local caches.

**Why Not Alternatives?**
- *Shared regional pull-through cache:* Adds a stateful HA proxy fleet to size,
  scale, and operate, plus regional multi-repo auth.
- *Single multi-cluster P2P mesh:* Couples failure domains and requires flat
  cross-cluster pod networking.
- *Active cross-cluster leader pulls:* Forces gateways to hold ACR credentials
  or forward tokens across clusters.

**Key v1 Tradeoff:** If all clusters deploy a brand-new layer at the exact same
second (`t = 0`), they all miss and fall back to ACR on the first wave. Shared
base layers, staggered/canary rollouts, autoscaling, and `429` retries are
absorbed immediately by warm peers. Active `202 IN_FLIGHT` waiting is deferred
to v2 if real-world rollouts show it is needed.

**Decisions Needed:**
1. **Entra App Registration:** Can target tenants provision a dedicated Entra
   App Registration with ring App Roles, or does v1 need a zero-App-Registration
   mTLS mode?
2. **TLS PKI:** Can v1 assume an existing internal CA / cert-manager / Key Vault
   PKI, or must it support pinned self-signed certs?
3. **Scope:** Is the default P2P backend sufficient for v1, or is Racer backend
   federation also required?

> Detailed wire protocol, JWT validation rules, YAML configuration, and
> Prometheus metrics are in the [Appendix: Technical Specification](#appendix-technical-specification).

## Problem

In a regional multi-cluster topology sharing one ACR, simultaneous deployments
still hit ACR throttling even when every cluster runs Gantry:

1. **Per-cluster cold-start multiplication.** Each cluster independently
   recruits up to `chair_seed_count` (default `8`) origin pullers per digest per
   rollout (see
   [Gantry Deterministic Cold Seeding with Rotating Lease Chairs](gantry-cold-pull-rotating-chair.md)).
   Across `C` clusters deploying an image with `L` layers at once, up to
   `C * chair_seed_count * (L + 2)` concurrent origin pulls hit the same
   regional ACR.
2. **HTTP `429` retry storms.** When ACR begins throttling a subset of clusters,
   those clusters back off and retry directly against ACR without knowing that
   sibling clusters in the same region have already finished pulling and caching
   the exact same `sha256` layers.
3. **Un-deduplicated metadata and auth calls.** Outside the blob pull path,
   tag-addressed manifest requests (`manifests/<tag>`) return `503` so
   containerd falls through directly to ACR from every node, delegated-auth
   nodes perform per-host `oauth2/token` exchanges, and cold `HEAD` misses reach
   origin directly. (See [Complementary ACR Throttling Considerations](#complementary-acr-throttling-considerations).)

## Goals

- Allow clusters in a small regional ring (`<= 10` clusters) to reuse
  already-cached OCI digests (`manifests`, `configs`, and `layers`) from peer
  clusters before contacting ACR.
- Strictly preserve **passive, read-only peering**: Cluster B never pulls a
  layer from ACR on behalf of Cluster A. If no peer cluster already holds the
  digest, Cluster A pulls directly from ACR.
- Keep each cluster's DHT, Lease chairs, failure domains, and containerd store
  completely cluster-local without requiring flat cross-cluster pod networking.
- Establish a minimal-privilege cross-cluster security boundary using Entra ID
  Workload Identity / UAMI and verified TLS 1.3, with zero cross-cluster ACR
  credential forwarding and zero `AcrPull` permissions on gateway pods.
- Fail open: any peer cluster outage, timeout, auth error, or `429` shedding
  falls back cleanly to direct ACR pulls without stalling deployments or
  poisoning local negative caches.

## Non-goals

- **Remote-triggered origin pulls (`please_pull` across clusters).** Gateways
  never contact ACR and never initiate pulls for remote clusters.
- **Cross-cluster in-flight coordination or regional leader election.** This
  proposal intentionally uses simple `200`/`404` passive probes rather than
  `202 IN_FLIGHT` waiting or regional HRW staggering (noted as an optional
  additive follow-up if needed).
- **Multi-tenant per-repository ACR authorization within a ring.** Clusters with
  different ACR pull trust boundaries belong in separate federation rings (or do
  not federate).
- **Per-registry digest isolation across federated and non-federated registries
  on the same cluster.** Within a ring, content-addressed `sha256` equality is
  sufficient regardless of which upstream registry originally supplied the
  digest.
- **Cross-cluster tag resolution.** Tag-to-digest bindings are not
  self-verifying and carry a separate poisoning surface (see
  [Gantry Detailed Design](gantry-detailed-design.md)).
- **Large rings (`> 10` clusters) or dynamic regional discovery services.**
  Static/GitOps ring configuration is sufficient for `<= 10` clusters.
- **Racer backend federation.** This design targets Gantry's default P2P
  backend; Racer integration is left as an open question.

## Architecture Overview

```text
  Cluster A                                      Cluster B
  +-------------------------------------+        +-------------------------------------+
  | containerd -> gantry agent (:5000)  |        | gantry agents (:5001, local DHT)    |
  |   -> local store -> local DHT       |        |   ^                           ^     |
  |   -> local chair (please_pull)      |        |   | FindProviders             | GET |
  |        |                            |        |   | (client-mode DHT)         |     |
  |        | 1. Check local gateway     |        |   +--------+------------------+     |
  |        |    (:5003, ClusterIP)      |        |            |                        |
  |        v                            |        | +----------+----------------------+ |
  | +---------------------------------+ |        | | gantry gateway (:5443)          | |
  | | gantry gateway (:5003 internal) | | TLS1.3 | | external HTTPS (ILB / PrivLink) | |
  | |  - parallel HEAD to <=9 peers   +-+------->+ |  - validates Entra JWT + ring   | |
  | |  - GET from first 200 peer      | | +Entra | |  - read-only local swarm fetch  | |
  | |  - else 404                     | |  JWT   | |  - NO outbound peers, NO ACR    | |
  | +----------------+----------------+ |        | +---------------------------------+ |
  |                  |                  |        +-------------------------------------+
  |                  | 2. On 404/error: |
  |                  v                  |
  |       Cluster A chair pulls         |
  |       directly from regional ACR    |
  |       using Cluster A local auth    |
  +-------------------------------------+
```

### The `gantry gateway` Subcommand

Federation is packaged as a new `gateway` subcommand on the existing `gantry`
binary and deployed as an optional, small `Deployment` (typically 2-3 replicas
per cluster behind an Azure Internal Load Balancer or Private Link Service).

Running the gateway as a dedicated Deployment rather than on every DaemonSet
node keeps the credential, certificate, and network blast radius minimal:

- **Unprivileged workload.** Runs as non-root with a read-only root filesystem,
  no `hostPath` mounts, no `hostPort`, and no containerd socket access.
- **No ACR credentials.** The gateway never talks to ACR and does not hold an
  `AcrPull` role assignment or static registry credentials.
- **Minimal Kubernetes RBAC.** Needs only read-only `get` and `list` on
  `coordination.k8s.io/leases` in Gantry's namespace to read existing chair
  Leases for libp2p bootstrap. It never claims, renews, or mutates a chair Lease.
- **Client-mode DHT participation.** The gateway runs a libp2p Kademlia DHT host
  in **client mode** (not server mode) bootstrapped from the active chair
  Leases. It can execute `FindProviders(digest)` against the local cluster's
  swarm without entering server-mode routing tables or scaling with node count.

### Structural Dual-Listener Separation

Each gateway pod exposes two strictly separated HTTP listeners so loop
prevention and SSRF isolation are enforced by topology, not only by headers:

1. **Internal egress listener (`:5003`, ClusterIP Service only).**
   - Restricted via `NetworkPolicy` to ingress from local `gantry` DaemonSet
     pods only. Never exposed on an ILB or Private Link.
   - Accepts miss queries from local Gantry agents, strips any registry
     credentials, fans out parallel `HEAD` probes to configured peer gateways,
     and streams `GET` from the first peer returning `200 OK` (or returns `404`
     if no peer has the digest).
2. **External federation listener (`:5443`, HTTPS TLS 1.3 via ILB or Private Link).**
   - Accepts inbound `HEAD` and `GET` requests from authenticated peer cluster
     gateways only.
   - Queries only the local cluster's DHT (`FindProviders`) and fetches bytes
     from local Gantry agents' `:5001` transfer endpoint with
     `Gantry-Mirrored: 1`.
   - Has **no outbound federation client** and **no ACR origin client** wired
     into its handler. Cross-cluster request chaining (`C3 -> C2 -> C1`), open
     proxying, and remote-triggered ACR pulls are structurally impossible.

## Request Flow

### Pull Priority Hierarchy (Layer `foo`)

When a node in Cluster A needs a digest-addressed layer `foo` (`sha256:...`),
Gantry resolves it strictly from closest to furthest, stopping at the first tier
that can serve `foo`:

```text
  Node in Cluster A requests layer foo (sha256:...)
    |
    | 1. Local node store (containerd content store on this node)
    |    HIT  -> serve locally (0 network hops)
    |    MISS
    v
    | 2. Intra-cluster P2P (Cluster A local DHT -> local peer :5001)
    |    HIT  -> stream from peer inside Cluster A (0 cross-cluster, 0 ACR)
    |    MISS -> cold-start chair selected in Cluster A (please_pull)
    v
    | 3. Regional peer clusters (Cluster A gateway :5003 -> peer gateways :5443)
    |    HIT  -> peer cluster already holds foo (200 OK)
    |            stream to Cluster A chair -> commit & advertise in Cluster A DHT
    |            (0 ACR calls; peer clusters never pull from ACR for Cluster A)
    |    MISS -> no peer cluster has foo (404) or peer gateway unavailable/429
    v
    | 4. Regional ACR (origin fallback)
         Cluster A chair pulls foo directly from ACR with Cluster A local auth
         -> commit & advertise in Cluster A DHT
```

| Priority | Source | Scope | Trigger | ACR Calls |
| --- | --- | --- | --- | --- |
| **1** | Local containerd content store | Requesting node | Always checked first | `0` |
| **2** | Intra-cluster Gantry peers | Cluster A (local DHT + `:5001`) | Local store miss | `0` |
| **3** | Regional peer cluster gateways | Federation ring (`<= 10` clusters, `:5003 -> :5443`) | Cluster A cold-start chair miss | `0` (read-only `200`/`404`) |
| **4** | Regional ACR | Upstream registry | Regional miss (`404`) or gateway error/timeout | Bounded by `chair_seed_count` |

Two properties make this hierarchy compose cleanly with Gantry's existing
cold-start behavior:

- **Intra-cluster fan-out after Tier 3 or Tier 4:** Only Cluster A's selected
  cold-start chair(s) cross into Tier 3 or Tier 4. Once a chair commits `foo`
  and advertises it in Cluster A's local DHT, every other node in Cluster A
  pulls `foo` at **Tier 2** (intra-cluster P2P).
- **Retry promotion on ACR `429`:** If a Tier 4 pull is throttled by ACR and
  retried after backoff, the chair re-checks **Tier 3** before calling ACR
  again. Any sibling cluster that finished pulling `foo` in the meantime absorbs
  the retry at Tier 3.

### Integration Seam in `gantry agent`

Gantry's intra-cluster mirror, DHT, transfer server, and chair election remain
unchanged. Integration happens at the `OriginPuller` boundary constructed for
the agent's origin pull clients:

When `federation_gateway_url` is configured, a thin federation-first
`OriginPuller` decorator wraps the underlying ACR origin client:

1. On `Pull(ctx, ref)` or `Head(ctx, ref)`, the decorator calls Cluster A's
   local gateway internal listener (`:5003`) for `ref.Digest` with all delegated
   registry authorization stripped from the context.
2. **Federation hit (`200 OK`):**
   - For `Pull`, the decorator returns the response body stream directly to the
     existing chair puller. The chair verifies `sha256` end-to-end through the
     containerd content writer, commits the blob/manifest to containerd, and
     advertises it to Cluster A's local DHT for intra-cluster P2P fan-out.
   - For `Head`, the decorator returns the peer's verified `Content-Length` and
     `Content-Type` without contacting ACR.
3. **Federation miss (`404`) or gateway failure/timeout:**
   - The decorator immediately delegates to the wrapped ACR origin client, which
     pulls directly from ACR using Cluster A's existing local credentials
     (delegated kubelet/containerd auth or configured fallback credentials).

### Behavior Under Simultaneous Multi-Cluster Deployments

Pure `200`/`404` passive federation handles regional traffic across rollout
patterns without active coordination:

- **Shared base layers, wave/canary rollouts, and autoscaling:** Any layer
  already present on any peer cluster in the ring returns `200 OK` on the first
  probe with zero ACR calls.
- **Simultaneous `t = 0` cold start on a brand-new layer:** At `t = 0`, no
  cluster holds the layer yet, so peer gateways return `404` and each cluster's
  cold-start seed cohort falls back to ACR. Gantry already bounds each cluster's
  pull count via `chair_seed_count`. As soon as the first clusters finish
  pulling and advertising the layer locally, any slower cluster - and any
  throttled cluster retrying after HTTP `429` backoff - probes peer gateways
  again and receives `200 OK` from the warm peers instead of repeating ACR
  requests.

### Local Gateway Deduplication and VNet Peering Egress

When `chair_seed_count > 1` (default `8`), multiple local chairs in Cluster A
can miss the same digest concurrently and call Cluster A's local gateway at the
same time. Without deduplication, Cluster A would issue redundant cross-cluster
`HEAD` fan-outs and pull multiple copies of the same layer over Azure same-region
VNet peering (incurring unnecessary per-GB peering transfer charges and extra
load on Cluster B's gateway).

Cluster A's internal gateway listener should:

1. **`singleflight` peer `HEAD` probes per digest**, caching the winning peer
   endpoint briefly (for example, a few seconds) so concurrent local chairs do
   not multiply probe fan-out.
2. **Avoid redundant cross-cluster `GET` transfers per digest** by
   **streaming/teeing** one cross-cluster `GET` response to concurrent local
   chair callers via a bounded in-memory buffer (no disk required on the
   gateway). Simply rejecting excess local chairs with `404` would send them
   straight to ACR, defeating federation; teeing preserves full local seed
   fan-out inside Cluster A while paying for only one copy across the
   cross-cluster VNet boundary. (Alternatively, clusters running with
   `chair_seed_count: 1` avoid duplicate cross-cluster streams without teeing.)

## Alternatives Considered

### 1. Regional Pull-Through Cache / Hub Tier
Deploy a shared regional OCI caching service in front of ACR and point every
cluster's `upstream_registries` at it.
- **Why not chosen:** Requires sizing, scaling, and operating a stateful HA
  regional storage/proxy fleet, adds a mandatory hop to all cold pulls, and
  needs a regional private-repo authorization layer in front of ACR.

### 2. Flat Multi-Cluster DHT and Shared Chair Leases
Point multiple clusters at one shared chair Lease namespace and join them into a
single regional libp2p DHT.
- **Why not chosen:** Requires flat L3 pod/node reachability across clusters
  (non-overlapping CIDRs or cross-cluster overlay), exposes plaintext `h2c`
  transfer traffic across cluster boundaries, and couples DHT and Lease failure
  domains across all clusters.

### 3. Active Cross-Cluster Leader Pulls (Remote `please_pull`)
Use regional HRW to elect one cluster to pull a cold digest from ACR on behalf
of peer clusters.
- **Why not chosen:** Violates the requirement that Cluster B never pull from
  ACR on behalf of Cluster A; requires either granting `AcrPull` to gateways
  plus implementing native Entra-to-ACR OAuth exchange in Gantry, or forwarding
  delegated ACR tokens across clusters; introduces cross-cluster quota and disk
  amplification risk.

### 4. Passive Peering with `202 IN_FLIGHT` + HRW Rank Stagger
Keep read-only peering, but have gateways also expose `202 IN_FLIGHT` when the
local cluster is already pulling a digest and have non-leader clusters wait a
short rank-based grace window before going to ACR.
- **Why deferred:** Adds cross-cluster polling, stall-timeout handling, and wait
  latency on cold layers. Keeping v1 strictly `200`/`404` is simpler and already
  relieves shared-layer, staggered, and `429`-retry traffic while leaving
  `202 IN_FLIGHT` as a clean, backward-compatible v2 extension if `t = 0`
  bursts still overwhelm ACR.

## Open Questions

1. **Entra App Registration policy:** Can target customer tenants provision a
   dedicated Entra App Registration with ring App Roles, or should v1 also
   prioritize a zero-App-Registration auth mode (for example, regional CA mTLS)
   for restricted tenants?
2. **Server TLS certificate management:** Should v1 assume an existing internal
   CA / cert-manager / Key Vault PKI for gateway TLS certs, or also ship
   first-class support for pinned self-signed gateway certificates?
3. **Local gateway stream teeing vs. bounded concurrency:** For clusters running
   `chair_seed_count > 1`, should v1 implement in-memory stream teeing on
   `:5003` so only one copy crosses VNet peering, or start with `singleflight`
   on `HEAD` probes plus operator guidance on `chair_seed_count`?
4. **Racer backend support:** Does regional federation also need to integrate
   with Gantry's Racer backend, or is the default P2P backend sufficient for v1?
5. **Follow-up `202 IN_FLIGHT` / cold-start stagger:** After measuring real
   multi-cluster rollouts with passive `200`/`404` federation, determine whether
   the initial `t = 0` simultaneous wave still warrants adding `202 IN_FLIGHT`
   status or short cluster jitter.

---

## Appendix: Technical Specification

### Wire Protocol

#### External Federation Listener (`:5443`, HTTPS TLS 1.3)

| Method and Path | Purpose | Required Headers | Responses |
| --- | --- | --- | --- |
| `HEAD /federation/v1/blobs/<digest>` | Check whether this cluster currently has `<digest>` servable from at least one live local peer. | `Authorization: Bearer <entra_jwt>`, `Gantry-Federated: 1` | `200` (with `Content-Length`, `Content-Type`, `Docker-Content-Digest`, `Accept-Ranges: bytes`), `401`, `403`, `404`, `429`, `503` |
| `GET /federation/v1/blobs/<digest>` | Stream `<digest>` from a local peer in this cluster's swarm. Supports optional `Range: bytes=N-M` for Artifact Streaming compatibility. | `Authorization: Bearer <entra_jwt>`, `Gantry-Federated: 1` | `200` / `206` (with `Content-Length`, `Content-Type`, `Docker-Content-Digest`), `401`, `403`, `404`, `429` (with `Retry-After`), `503` |

Notes on external handler behavior:

- `<digest>` must be a valid `sha256:<64-hex>` OCI digest; anything else returns
  `400 Bad Request`. Tag-shaped references are never accepted.
- Requests missing `Gantry-Federated: 1` return `400 Bad Request` as
  defense-in-depth alongside the structural port separation.
- On `HEAD`, the gateway runs a bounded `FindProviders(digest)` lookup against
  the local DHT and verifies that at least one returned local peer answers
  `HEAD` on `:5001` (`Gantry-Mirrored: 1`) before replying `200 OK`. This avoids
  advertising stale DHT records to peer clusters and returns the stored manifest
  or blob `Content-Type` from the peer's media-type lookup.
- On `GET`, the gateway opens the stream from a local peer on `:5001`
  (`Gantry-Mirrored: 1`) **before** acquiring a remote-serve semaphore slot, so
  missing digests always return `404` rather than `429` even under load. If a
  local peer responds `404` or `429`, the gateway tries the next local DHT
  provider before returning `404` or `429`.

#### Internal Egress Listener (`:5003`, ClusterIP)

| Method and Path | Purpose | Responses |
| --- | --- | --- |
| `HEAD /internal/v1/blobs/<digest>` | Parallel `HEAD` probe across configured peer gateways within `probe_timeout` (default `250ms`). | `200` (first peer hit) or `404` |
| `GET /internal/v1/blobs/<digest>` | Parallel `HEAD` probe across configured peer gateways (reusing any in-flight or short-cached hit), then stream `GET` from the first `200` peer. | `200` stream or `404` |

The internal listener never accepts or forwards an `Authorization` header from
the calling agent.

### Trust Model and Authentication

#### Scoped Federation Rings

Federation operates on explicit, operator-defined **rings** (for example,
`prod-eastus`, `staging-eastus`). Each ring is a shared read trust domain:

- All clusters admitted to ring `R` are trusted to read any `sha256`-addressed
  blob or manifest cached in another member cluster's Gantry store.
- Clusters belonging to different tenants or stricter compliance boundaries are
  placed in separate rings or left unfederated.
- Within a ring, content-addressed `sha256` equality is sufficient; the gateway
  does not restrict serves by which upstream registry originally supplied the
  layer.

#### Mutual Authentication: Entra ID Workload Identity + TLS 1.3

Because cross-cluster traffic traverses VNet peering, ILBs, or Private Link
outside single-cluster `NetworkPolicy`, both sides of every cross-cluster
connection are authenticated:

1. **Client identity (`Cluster A -> Cluster B`) via Entra ID Workload Identity:**
   - Provision one Entra App Registration per federation (or per environment)
     with a dedicated Application ID URI (for example,
     `api://<gantry-federation>`) and one App Role per ring (for example,
     `Ring.prod-eastus`).
   - Provision one user-assigned managed identity (UAMI) per cluster's gateway
     `ServiceAccount` (`gantry-system/gantry-gateway`), federated with the
     cluster's AKS OIDC issuer and assigned the ring's App Role. This UAMI needs
     **no Azure RBAC permissions** (no `AcrPull`, no subscription roles).
   - Outbound gateways acquire and cache short-lived Entra access tokens for
     `scope = api://<gantry-federation>/.default` and refresh proactively before
     expiry.
   - Inbound gateways validate every request's JWT **offline** against cached
     Entra OIDC JWKS (no per-request network call to Entra):
     - Verify signature (`RS256`) and key ID against the tenant's OIDC JWKS
       (refreshed on rotation with rate-limited fallback).
     - Require exact `tid` (tenant ID) and `iss`.
     - Require exact `aud == api://<gantry-federation>`. Never accept generic
       Azure audiences (`management.azure.com`, `containerregistry.azure.net`,
       or Microsoft Graph) to prevent confused-deputy token replay.
     - Require valid `exp` and `nbf` (with small bounded clock skew).
     - Authorize ring membership by checking that `roles` contains the
       configured ring App Role (or, as an optional fallback where App Roles are
       not used, checking `oid` against an explicit allowlist of cluster UAMI
       object IDs).
   - Removing a cluster from a ring revokes its App Role assignment in Entra
     without editing ConfigMaps on every remaining cluster (taking effect once
     existing short-lived tokens expire).

2. **Server identity (`Cluster B -> Cluster A`) via verified TLS 1.3:**
   - The `:5443` external listener requires TLS 1.3 with a server certificate
     matching the gateway's configured DNS or IP SAN.
   - Outbound gateways strictly verify peer server certificates against either
     a configured CA bundle (enterprise PKI, cert-manager, or Azure Key Vault
     issuer) or an explicit per-peer certificate/public-key pin in the ring
     configuration.
   - Disabling server certificate verification (`InsecureSkipVerify` without
     pinning) is forbidden: an unverified server could harvest Cluster A's
     Entra federation JWT and replay it to other clusters in the ring.

3. **Zero credential forwarding:**
   - Local pod `imagePullSecret` credentials, Basic credentials, and ACR Bearer
     tokens never cross the cluster boundary. The `OriginPuller` decorator
     explicitly clears delegated registry authorization before calling `:5003`,
     and the internal gateway listener ignores any inbound `Authorization`
     header.

4. **End-to-end content integrity:**
   - Every digest fetched through federation is hashed incrementally and
     verified against its expected `sha256` digest by Cluster A's containerd
     content writer (and again by containerd on commit). A compromised peer
     cluster cannot tamper with blob or manifest contents.

#### Residual Risks and Threat Boundaries

| Risk | Mitigation / Acceptance |
| --- | --- |
| **Within-ring JWT replay.** If all clusters in ring `R` share one `aud`, a compromised Cluster B could replay Cluster A's Entra JWT to Cluster C until token expiry. | Accepted within a shared trust ring: Cluster B already holds equivalent read rights via its own ring JWT, so replay affects only per-caller audit logs and rate-limit attribution, not data confidentiality. |
| **Multi-registry digest visibility.** On a cluster mirroring multiple registries, any cached `sha256` digest in the local Gantry swarm is readable by ring peers that know the digest. | Accepted by design: within a ring, `sha256` match is sufficient regardless of source registry. Clusters that require stricter registry isolation should not join the same ring. |
| **Peer gateway DoS / local starvation.** A remote cluster rollout could flood Cluster B's gateway and starve Cluster B's local nodes. | Mitigated by dedicated remote-serve concurrency and bandwidth caps on `:5443` (independent of intra-cluster `:5001` transfer quotas), shedding excess with `429` and `Retry-After`. |
| **Gateway compromise on Cluster B.** | Blast radius is limited to read-only access to already-cached digests in Cluster B's swarm and read-only ring queries. The gateway holds no `AcrPull` credential, no host mounts, no containerd socket, and no Lease write permissions. |

### Failure Isolation and Guardrails

- **Bounded probe latency:** The parallel `HEAD` fan-out across `<= 9` peers is
  bounded by `probe_timeout` (default `250ms`) and cancels remaining probes as
  soon as the first peer returns `200 OK`. A regional miss adds at most
  `probe_timeout` before falling through to ACR.
- **Stream progress timeout:** Cross-cluster `GET` transfers enforce both a
  time-to-first-byte timeout and a read progress timeout (analogous to
  `origin_pull_progress_timeout`). If a peer stalls mid-stream, the gateway
  aborts and the local chair falls back to ACR (or containerd retries and picks
  up another peer).
- **Separate remote-serve caps:** External `:5443` enforces
  `max_concurrent_serves` (global) and `max_concurrent_serves_per_peer` (keyed
  by caller JWT `oid`), shedding overflow immediately with `429` and
  `Retry-After`.
- **Negative-cache isolation:** Federation errors (`401`, `403`, `404`, `429`,
  `5xx`, or transport failures) are treated as federation misses and fall back
  to ACR. They never enter Cluster A's local origin negative cache, so a broken
  or misconfigured peer cluster can never cause `ImagePullBackOff` on another
  cluster.
- **Readiness gating:** The external `:5443` listener returns `503` until the
  gateway has bootstrapped its client-mode DHT from local chair Leases and
  loaded the Entra JWKS bundle.

### Configuration and Deployment

Because rings are capped at `<= 10` clusters, ring membership is configured
statically via Helm values / GitOps ConfigMap (no regional discovery service
required). Each cluster can share the exact same peer list; the gateway
automatically skips its own entry by matching `cluster_name`.

#### Gateway Configuration (`gantry gateway`)

```yaml
cluster_name: aks-eastus-01
chair_namespace: gantry-system
transfer_port: 5001

internal_listen: "0.0.0.0:5003"
external_listen: "0.0.0.0:5443"
metrics_listen: "0.0.0.0:9095"

tls:
  cert_file: /etc/gantry-gateway/tls/tls.crt
  key_file: /etc/gantry-gateway/tls/tls.key
  ca_file: /etc/gantry-gateway/tls/ca.crt

auth:
  tenant_id: "00000000-0000-0000-0000-000000000000"
  audience: "api://gantry-federation-eastus"
  required_role: "Ring.prod-eastus"
  # Optional fallback when App Roles are not used:
  allowed_principal_ids: []

limits:
  probe_timeout: 250ms
  peer_first_byte_timeout: 3s
  peer_progress_timeout: 30s
  max_concurrent_serves: 32
  max_concurrent_serves_per_peer: 8
  max_concurrent_outbound_per_digest: 1

peers:
  - name: aks-eastus-01
    endpoint: https://gantry-gw.aks-eastus-01.internal:5443
  - name: aks-eastus-02
    endpoint: https://gantry-gw.aks-eastus-02.internal:5443
  - name: aks-eastus-03
    endpoint: https://gantry-gw.aks-eastus-03.internal:5443
    # Optional per-peer pin when not using a shared CA:
    # cert_sha256: "..."
```

#### Agent Configuration (`gantry agent`)

```yaml
# Optional. Empty disables regional federation.
federation_gateway_url: "http://gantry-gateway.gantry-system.svc.cluster.local:5003"
```

#### Kubernetes Deployment Shape

- Disabled by default in both the standalone Helm chart and operator-managed
  installations; enabled explicitly when `federation.enabled=true`.
- Two Kubernetes Services:
  - `Service/gantry-gateway-internal` (`ClusterIP`, port `5003`) targeted by
    local `gantry` agents.
  - `Service/gantry-gateway` (`LoadBalancer` with Azure internal load balancer
    annotation, or Private Link Service target, port `5443`) targeted by peer
    clusters.
- `NetworkPolicy` restricts `:5003` ingress to local `gantry` DaemonSet pods and
  restricts `:5443` ingress to peer cluster VNet/gateway CIDRs.

### Observability

Federation emits its own Prometheus counters and histograms so true ACR traffic
(`p2p_origin_pull_*`) stays strictly separated from cross-cluster peer traffic:

- `gantry_federation_probe_total{peer, outcome}` (`hit`, `miss`, `timeout`,
  `auth_error`, `rate_limited`, `error`) and
  `gantry_federation_probe_duration_seconds{outcome}`.
- `gantry_federation_pull_total{kind, outcome}` (`hit`, `miss`, `error`) and
  `gantry_federation_pull_bytes_total{kind, peer}`.
- `gantry_federation_serve_total{kind, outcome}` (`served`, `not_found`,
  `rate_limited`, `auth_rejected`, `error`) and
  `gantry_federation_serve_bytes_total{kind}`.
- `gantry_federation_auth_jwks_refresh_errors_total` and
  `gantry_federation_auth_token_errors_total`.

OpenTelemetry `traceparent` headers propagate across `:5003` and `:5443` so
regional peer hits appear as child spans of the requesting node's pull trace
while scrubbing any bearer tokens from span attributes.

### Complementary ACR Throttling Considerations

Blob federation eliminates cross-cluster duplicate blob and digest-manifest
downloads once any cluster in the ring has a digest. Operators seeing regional
ACR throttling should also keep three orthogonal multipliers in mind:

1. **Per-cluster `chair_seed_count`:** Lowering `chair_seed_count` from its
   default of `8` (for example to `1-2`) directly reduces the initial `t = 0`
   burst across `C` clusters by `4x-8x`.
2. **Tag resolution and delegated `oauth2/token` exchanges:** Gantry returns
   `503` on tag-shaped manifest requests (`manifests/<tag>`) so containerd
   resolves tags directly at ACR from every node, and in delegated-auth mode
   containerd performs a separate `oauth2/token` exchange against ACR for the
   loopback mirror host. Workloads hitting ACR API rate limits should prefer
   digest-pinned image references (`@sha256:...`) where possible.
3. **Origin `429` pacing:** Gantry's origin client does not currently apply a
   per-registry concurrency cap or honor `Retry-After` backoff on `429`, and
   delegated-auth cold starts do not short-circuit on `FailureRateLimited`.
   Addressing origin `429` handling pairs naturally with passive federation so
   throttled clusters back off cleanly and hit warm peer gateways on retry.
