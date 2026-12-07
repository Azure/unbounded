# Racer core simulation

## Summary

Racer's decision logic (read path, peer routing, placement, caches, admission, and control-plane
steps) lives in a sans-IO crate, `racer-core`. The production dataplane and cluster control call
it. The deterministic simulation harness, `racer-dst` (`cmd/racer/dst`), calls the same code: it
runs the real application on simulated I/O and checks invariants. Runs are deterministic: a
scenario and a choice stream (seed) always give the same trace hash.

## Goals

- Run the same decision code as production, not a model of it.
- Deterministic replay from a seed.
- Check safety, resource and liveness invariants on every run.
- Small runs in `cargo test -p racer-dst` and `make racer-dst`.

## Non-goals

- Measuring performance. Simulated time orders events; it does not predict latency.
- Changing production behavior through the simulation. Generic code has defaults that compile to
  the production types (for example `TickLru<.., G = Ungrouped>`).

## racer-core

Path: `cmd/racer/core`, crate `racer-core`, lib `racer_core`.

Depends only on `topology`, `racer-wire`, `racer-flow-core` (re-exported as `racer_core::flow`),
and `sha2`.

### Purity rules

- No I/O, clocks, threads, or OS randomness. Callers pass time in (a monotonic `Instant`, and
  wall time where a rule needs it) and randomness as an explicit RNG (`rng::SplitMix64`).
- `core/clippy.toml` disallows `Instant::now`, `SystemTime::now`, and `thread::spawn`; `make racer-lint`
  runs Clippy with `-D warnings`.
- `hack/scripts/racer-purity-graph.py` (also in `make racer-lint`) fails when a pure crate depends on an IO
  crate such as `racer-io`.

### Modules

| Module | Contents |
| --- | --- |
| `admission` | `ResourceClass`, `Limits`, `Floors`, and `Rules` (progress and weighted admission) |
| `cache` | `TickLru`, `OrderedLru`, per-cache reclaim lanes (`Grouping`, `Lanes`), segment value and retention scoring |
| `prefetch` | Prefetch priorities, owner peer-operation pages and result records, the owner fill budget (`OwnerBudget`), retry backoff |
| `rng` | `SplitMix64`, the explicit deterministic RNG |
| `liveness` | `Silence` (silent next hops and pings) and `Rank0Watch` (rank 0 owners that hang or fail) |
| `route` | Direct-route rules shared by app and wire (`validate`, `decide_hop`), failure tables, exchange outcomes, and response validity rules |
| `subscriptions` | Sans-IO subscription scheduler |
| `read` | Errors, worker map, peer responses, metadata refresh, serve and persist policy, range slots, candidate order and response classes |
| `read::budget` | `AcquisitionBudget`, route link limits, hot page shedding (`shed_hot_page`) and helper fanout |
| `read::walk` | `Fill`: one read's acquisition as a sans-IO state machine (owner targets, the candidate walk, hedges, stale membership refresh, fallback and waits, origin, the post-412 walk, publication), driven by both the dataplane and racer-dst |
| `read::acquisition` | `PageAcquisition`: the walk plus the rankings, memberships and answers the dataplane keeps beside it, as effects (`Effect::Io`, `Report`, `Done`) and inputs |
| `read::effect` | `EffectId`s that pair each machine effect with its answer |
| `read::errors` | The retry/terminal table over the closed `Error` enum |
| `read::window` | `ReadWindow`: one range read's window of pages (probes, fills) |
| `read::serve` | `ServeDecision`: per-page streaming counters, hot page shedding and the serve dispatch |
| `read::cohort` | `MetadataCohort`: metadata refresh cohorts on a flight table |
| `read::hints` | Orphan copy notices and successor hints |
| `read::flight` | Singleflight step functions (join gates, wait/elect, handover, publish, fail) used by production `src/read/flight.rs` |

### Production callers

- The dataplane (`cmd/racer/src`) calls `racer_core` directly. Page fills drive
  `racer_core::read::acquisition::PageAcquisition`, which wraps `racer_core::read::walk::Fill`
  (built by `CandidatePolicy::acquisition` in `src/read/candidates.rs`, driven from `acquire_once`
  in `src/read/fill.rs`). Range reads use `racer_core::read::window::ReadWindow`
  (`src/read/range_stream.rs`), and metadata refreshes use `racer_core::read::cohort`
  (`src/read/metadata.rs`). The memory cache uses `racer_core::cache` with `ByCache` grouping
  (`src/memory.rs`). Peer serving decides and sheds hot pages with
  `racer_core::read::serve::ServeDecision` (`src/peer/server.rs`).
- Production uses the ping and copy offer caps (`MAX_PINGS_IN_FLIGHT`,
  `MAX_OFFERS_IN_FLIGHT` in `racer_core::liveness`).
- `racer-authority` exposes pure rule functions in `authority/src/rules/` (seat
  lottery and renewal, primary contention and plan pass, seat admission, authorization). Wall
  time and entropy are inputs: `now_micro` takes a
  `SystemTime` (`authority/src/rules/election.rs:126`) and `new_key` takes an `Entropy`
  (`authority/src/rules/keyring.rs` `new_key`).

## racer-dst

Path: `cmd/racer/dst`, crate and binary `racer-dst`. One engine, one choice stream, one cost
model (`dst/costs.toml`) and one invariant set serve every scenario (`dst/src/lib.rs`).

| Module | Role |
| --- | --- |
| `engine` | Virtual time in `u64` ns, event queue with deterministic ties, trace hash |
| `choices` | The choice stream: seeded PRNG, record and replay, shrinking, seed files |
| `costs` | The cost table for simulated disk and NIC operation latency |
| `world`, `fixture` | Nodes, roles, the one-thread scheduler and faults over simulated `racer-io` |
| `authority` | Control plane: real `racer-authority` authorities against the fake API |
| `invariants`, `determinism` | Invariant registration, double-run trace comparison and failure shrinking |
| `scenario`, `scenarios` | Scenario builder and the catalog run by `make racer-dst` |

### Full fidelity

Real application code runs on the simulated driver. `dst/FULL.md` describes the control plane
world (real authorities against `simulation::FakeKube`, built with racer-authority's `dst`
feature), its fault model and invariants.

### Scenarios and seeds

`make racer-dst` runs `dst/seeds/ci.txt` (each entry twice, comparing trace hashes); the catalog
is `dst/src/scenarios.rs`. `DST_SEEDS` takes a seed file path or a count of seeds per non-app
scenario, and `DST_FILTER` selects scenarios by name.

## Determinism and replay

- All time comes from simulated clocks and all randomness from a seed. World scenarios draw every
  choice from the choice stream (`dst/src/choices.rs`). App scenarios (`app-*`) take one seed from
  the stream and run the whole-application harness (`racer::app::dst`) with its own simulated OS,
  clock and seeded generator. `dst/clippy.toml` disallows randomly seeded hash maps.
- Each recorded event feeds an order-sensitive trace hash. `make racer-dst` runs every seed entry
  twice and fails when the hashes differ.

To reproduce a run, use the same scenario and seed in a seed file entry with `DST_SEEDS`.

## Invariants

Every run checks its scenario's invariants (`dst/src/invariants.rs`); a failure is reported with
time, node and detail.

## Design decisions found through simulation

These are production rules that simulation (first racer-sim, now racer-dst) motivated. Code
comments refer to them by name.

### Joining members

A new member is added to the membership only after it reports that it serves peer links
(`src/control/session.rs` `mark_serving`). Before that, a listed member would refuse every link
and reads toward it would fail. Joins are batched by a hold that grows with membership size
(`join_hold_secs` in `authority/src/rules/primary.rs`), so clients stay within one version
during large enrollments instead of falling back to full images.

### Hot page fanout

An owner with more than `HOT_PAGE_QUEUE_BYTES` of queued egress for one page sheds further readers
with `Overloaded`, and readers return to the page's other owners
(`core/src/read/budget.rs`). The limit is in bytes so it means the same backlog for 1 MiB
simulated pages and 16 MiB production pages. A page is sent by at most `REPLICAS` owners.

### Direct routes

Every exchange is one direct link inside a pool of at most 256 members. The read walk still meters
link credits internally (`MAX_ROUTE_LINKS` in `core/src/read/budget.rs`), but no link budget is on
the wire.

## Known limitations

These are bounded behaviors, not bugs, and are covered by tests or the invariants above.

- Origin requests per page can exceed one when rank 0 changes, a copy is lost, or origin returns
  5xx and the client retries.
- A helper probe spends its own grant (`walk::helper_grant`: `HELPER_ATTEMPTS`, `HELPER_LINKS`),
  never the walk's, once per walk, so a helper that fails still leaves the remaining owners
  funded. A page read that asks a helper may therefore send up to `HELPER_ATTEMPTS` attempts and
  `HELPER_LINKS` links beyond its page budget.
- Silence pings add peer messages under many probe timeouts. Each ping follows a timeout or a
  recheck, and a node has at most `MAX_PINGS_IN_FLIGHT` pings and `MAX_OFFERS_IN_FLIGHT` copy
  offers in flight, as in production.