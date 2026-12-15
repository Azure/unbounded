# Coordinating Machine maintenance

**Proposal following #1162.** Reserve one period of planned downtime per Machine.
Only one operation may act at a time. Two compatible operations can share a
drain, but neither a timeout nor a controller restart transfers ownership.

## The gap today

Centerpivot counts a Machine with a released, unfinished MachineOperation as
unavailable when assigning Site update slots. A suspended child does not count.
But a hard reboot can arrive **after** Centerpivot takes a slot and before the
ACL agent finishes `finalize`. Neither the slot nor the Node annotations for
Karpenter and Cluster Autoscaler exclude that reboot.

Other checks are local to their callers. For example, a host soft reboot waits
for out-of-band operations, but those operations can recover an unresponsive
host without waiting for the agent. Deleting a Node can trigger an agent repave
to apply configuration drift without creating a MachineOperation. In contrast,
the CLI's `machine repave` requests `HostReplace`.

## Proposal: reserve ownership and capacity together

Give a Machina maintenance controller sole write access to a new cluster-scoped
reservation ledger. Requesters submit durable plans; a single operation is a
one-step plan. The ledger holds only active reservations, keyed by Machine UID,
with the Site UID, plan UID, unique attempt ID, current step and executor,
phase and deadline. Retain the plan and its recovery evidence independently of
the Node and selector child. Deleting a requester asks for cancellation; it
cannot remove a live reservation.

1. **Queue.** Admit eligible plans in request order, breaking ties by UID.
   Selector parents still pace releases and count failures. Only released
   children compete; their executor reports `Pending` with the blocker so a
   budget wait is distinguishable from failure to pick up a child. Centerpivot
   chooses its candidates and queues before checking Nebraska: the check itself
   can take a grant. A confirmed no-update answer frees the reservation.
2. **Reserve.** Read the ledger, refresh inventory and policy, check both
   limits below and add the reservation with a `resourceVersion` precondition.
   Recompute on conflict or leader change. Reject ambiguous mappings or changes
   to the requested Machine UID, host identity or expected Node UID. Never admit a
   second plan for that Machine or host, even under a different name.
3. **Charge once.** For an opted-in Site, count the union of reserved and
   unavailable Machine UIDs against an explicit Site maintenance limit. Include
   Machines being deleted or recovering and Nodes missing, NotReady, cordoned
   or held with a maintenance taint. Also enforce Centerpivot's `maxUnavailable`
   over its managed subset, including competing disruptions there. Queued plans
   do not consume capacity; still count unfinished legacy work. Pin membership
   through recovery. With one slot and a missing Node, allow repair in place,
   never a new outage on its neighbor. An unexpected failure can exceed the
   limit; stop new outages until capacity returns.

A per-Machine Lease alone lets two Machines take the last Site slot. One
conditional write settles both races. The cost is contention and a size limit:
bound active entries, reserve space for recovery, and measure before sharding.
An unavailable ledger stops new work.

## Who may act

The coordinator owns the maintenance taint, drain and recovery for planned
updates, node repaves, node and host reboots, agent upgrades and resets, power
changes and host replacement. Existing executors keep their domain checks and
perform the work. Use the ledger's order instead of competing queue checks:
a later provider operation cannot make an admitted soft reboot wait for it.
Outstanding boot media still blocks unrelated work, even after failure.

Require a reservation **before** intentional Node deletion. In enforced Sites,
reject unplanned user deletes; treat unexpected Node loss as unavailability,
not permission to repave. Reconcile the durable request even if the delete
event was missed. A rebuilt Node must register tainted; verify its identity
and drain afresh before further disruption. Never replay its predecessor's
request. Replacement ends the plan and invalidates queued work for the old host.

Keep Karpenter's `do-not-disrupt` and Cluster Autoscaler's `scale-down-disabled`
through recovery and any hold. Track ownership separately and remove only
values maintenance set. Participating autoscalers reserve **before** voluntary
disruption and own their drain and storage checks. Gate allocation release too;
retirement blocks new work, and a reservation cannot authorize release or
undo an allocation fence. An integration that only sees deletion after drain
can protect release, not prevent the initial disruption. Annotations alone are
best effort, as are protections against forced removal.

## Recovering an abandoned reservation

Before dispatch, the coordinator conditionally marks the step `Armed` with
its exact request IDs. Cancellation competes with that write. Only the named
executor may accept the armed step, once. Verify the live reservation, journal
acceptance across restarts and reject stale commands and results. Bind the ACL
request IDs to the attempt without changing Trident's request format. Arm
stage and finalize separately, with the drain between them. Provider retries
must reuse the same step ID.

- **No step outstanding:** after a missed heartbeat or deadline, a successor
  can revoke the attempt by conditional write. Stop drain workers, reconcile
  in-flight evictions and recover moved workloads. Centerpivot ends any grant.
- **Once armed**, assume dispatch even if the sender crashed before recording a
  reply. Resume observation of that attempt: poll the provider handle, check
  boot evidence or match the ACL commit and running version. A missing owner,
  `Failed`, an expired deadline, removal of a request or even a Ready Node does
  not prove a paused agent cannot reboot later.
- **If uncertain**, retain ownership, slot and autoscaler protections. Keep
  the Node tainted whenever a restart is possible, even past a restart timeout.
  Require proof the action finished and cannot repeat, or a durable executor
  cancellation that serializes with execution, rejects future delivery and
  rules out pending reboot or activation. Otherwise an operator must isolate
  the host and fence outstanding provider actions before authorizing recovery
  such as replacement. Record the evidence and superseded attempt. Never
  unlock by age or by clearing a Centerpivot hold.
  This can stall a Site; expose the owner, age, blocker and next safe action.

## One drain, bounded work

For example, predeclare an agent upgrade followed by a node-stack reboot.
Observe the taint, record workload availability before eviction and honor
PodDisruptionBudgets. After the upgraded agent checks in and the first step
cannot act again, keep the taint and slot, recheck identity, deadlines and
new pods, then arm the reboot with a fresh ID. No open-ended appends. Stop on
failure or deadline; never skip an uncertain step. Keep ACL updates standalone
initially so another step cannot consume Nebraska's grant or mask a bad boot.

After the last safe step, verify the expected host and a Ready Node, remove
only the owned scheduling block, then wait for moved workloads and settle time
before conditionally releasing the matching attempt. On recovery timeout,
hold the reservation. A confirmed power-off releases ownership but still counts
as unavailable. Confirmed retirement leaves inventory. Keep
Centerpivot's app holds and late grant cleanup independent of ownership.

## Adoption and validation

Start in observation mode with today's checks. Enable enforcement per Site
only after existing work settles and every disruptive path participates or is
disabled. Refuse incompatible executors. This requires a guard where Trident can
resume a finalize; a controller-side check alone cannot provide it. Transfer
Node write permissions and ownership markers together. To roll back, stop
admissions and reconcile outstanding claims before reverting executors.

Race two leaders for one host and two hosts for one slot. Crash on both sides
of arming, delete the requester, then deliver a delayed finalize after takeover:
assert either continued protection or rejection, never an unguarded reboot.
Exercise a blocked eviction, a pod arriving between steps, Node recreation,
provider timeout, autoscaler retirement and mixed versions. Check for one drain
owner, no early slot return and preservation of external cordons and annotations.

## Open questions

- Which providers can prove cancellation, and which autoscalers can reserve
  before drain? What recovery path is available if the host is unreachable?
- **Should repeated node-only failures trip a circuit breaker?** A tainted hold
  already costs a slot; an untainted one can leave the next Machine eligible.
  Replay rollout histories and inject shared agent faults versus isolated host
  faults. Count distinct affected Machines per attempted cohort, not retries,
  grouped by Site, app, target version and failure reason over a rolling window.
  Compare alert-only with pausing new checks for that cohort: measure additional
  nodes exposed, false pauses and recovery after a successful canary. Choose a
  minimum sample, threshold and reset policy from that evidence. Keep existing
  cross-Site app holds independent.
