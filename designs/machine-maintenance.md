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

Host soft reboots wait for out-of-band operations, but the reverse isn't true.
Deleting a Node can trigger an agent repave without a MachineOperation; the
CLI's `machine repave` requests `HostReplace`. Rollouts control `spec.suspend`,
and allocation operations forbid it. Suspension cannot enforce mutual exclusion.

Azure illustrates two recovery hazards. `HostReplace` can recreate a VM under
the same resource ID. Its `Poll` can delete or create the VM, and even `giveUp`
can restore settings. Replaying hard reboot `Begin` can reboot the VM twice.

## Proposal: reserve ownership and capacity together

Only a Machina coordinator reads and writes the cluster-wide ledger of active
reservations. Requesters submit durable plans. Retain the plan and evidence
through recovery. Deleting a requester starts cancellation, not release.

1. **Bind at target selection**, including suspended children. Freeze Machine
   UID, stable host key and provider-specific incarnation (on Azure, canonical
   resource ID and VM ID respectively), plus Node UID when present. Reject
   unknown or ambiguous bindings. Reject drift at admission and execution.
   Only replacement may move the host through expected absence to a verified
   successor. Keep the key reserved throughout; invalidate old queued work.
2. **Queue by first eligibility**, using release time for suspended children
   and UID to break ties. Skip blocked plans without losing their place.
   Preserve rollout pacing and failure limits. Executors report budget waits
   as `Pending` to distinguish pickup from execution. Centerpivot reserves
   before checking Nebraska since the check can take a grant.
3. **Reserve** only if neither Machine UID nor host key is taken. Read the
   ledger, refresh inventory and policy, check both budgets and insert the
   binding, Site and plan UIDs, attempt ID and deadline in one compare-and-swap
   (CAS) using `resourceVersion`. Recompute on conflict or leader change.

Charge the union of reserved and unavailable Machine UIDs once per budget:
the opted-in Site's maintenance limit and Centerpivot's `maxUnavailable` for
its managed subset. Pin membership through recovery. Count missing, NotReady,
cordoned, deleting, tainted holds, recovery and unfinished legacy work, not
queued plans. At capacity or after an unexpected outage, allow repairs that
add no outage, never a new disruption on a neighbor.

A per-Machine Lease alone lets two Machines take the last Site slot. One
conditional write settles both races. The cost is contention and a size limit:
bound active entries, reserve space for recovery, and measure before sharding.
An unavailable ledger stops new work.

## Authorizing each step

The coordinator uses CAS on the reservation to arm or revoke a step. It posts
one current command per Machine: immutable binding, attempt ID, step ID, action
and executor identity. Only that executor can persist acceptance, latest
heartbeat and outcome for that tuple. Before acting, it needs confirmation
that the coordinator recorded acceptance by CAS against the still-armed step.
On restart redeliver only the same IDs, resume from durable receipts and reject
stale commands and reports. Never turn a duplicate delivery into a new action.

Require a capable executor and enforce authorization at the point of mutation,
including retries, cleanup and resumed work. A copied command or released
MachineOperation alone grants nothing. Disable legacy consumers and restrict
direct writes; reject paths that cannot enforce this rule. Replace competing
queue checks with ledger order, retaining domain checks such as outstanding
boot media. A later hard reboot cannot block an admitted soft reboot.

Separate read-only observation from advancement. Fence every provider write,
including those inside polling and rollback. After an ambiguous response,
retry only with proven provider deduplication for that action ID. Otherwise
observe or hold, even if no handle was saved.

## Node and autoscaler ownership

Require a reservation **before** intentional Node deletion. In enforced Sites,
reject unplanned user deletes; treat unexpected Node loss as unavailability,
not permission to repave. Reconcile the durable request even if the delete
event was missed. A rebuilt Node registers tainted; verify its identity and
drain afresh before further disruption. Never replay its predecessor's request.

The coordinator owns planned drains, recovery and the maintenance taint. It
alone writes Karpenter `do-not-disrupt` and Cluster Autoscaler
`scale-down-disabled` for maintenance. Reconcile the union of reservations,
recovery and independent holds, including Centerpivot holds after release.
Remove only owned values. For voluntary scale-down, the autoscaler reserves
first and owns the drain and storage checks. Gate allocation release
separately: retirement blocks new work and a reservation cannot override an
allocation fence. A post-drain hook is too late; annotations alone are best effort.

## Recovering an abandoned reservation

- **No outstanding step:** a successor may revoke by CAS and recover moved
  workloads. Centerpivot still ends any grant.
- **Once armed**, assume dispatch even without a receipt. Revocation stops
  new dispatch, not work already accepted. Observe boot evidence, ACL commit
  and version, or provider state. A missed heartbeat, `Failed`, a removed
  request or a Ready Node cannot rule out a late reboot.
- **If uncertain**, retain ownership, capacity and autoscaler protection.
  Keep the taint whenever a restart is possible, even past the deadline.
  Require proof the action finished and cannot repeat, or a durable executor
  cancellation that serializes with execution, rejects future delivery and
  rules out pending reboot or activation. Otherwise an operator must isolate
  the host and fence outstanding provider actions before authorizing recovery
  such as replacement. Record the evidence and superseded attempt. Never
  unlock by age or by clearing a Centerpivot hold.
  This can stall a Site; expose the owner, age, blocker and next safe action.

## One drain, bounded work

Treat draining as an armed step. Workers cannot evict directly; the sole
eviction writer checks the attempt at acceptance, serialized with revocation.
It durably records each in-flight eviction before sending with a pod UID
precondition. A worker paused after a client-side check can then do no harm.
Require durable proof the writer closed the step and every accepted eviction
settled before advancing or releasing. Otherwise remain uncertain.

For example, predeclare an agent upgrade followed by a node-stack reboot.
Observe the taint, record workload availability and honor PodDisruptionBudgets.
After the upgraded agent checks in and the first step cannot act again, keep
the taint and slot, recheck identity, deadlines and new pods, then arm the
reboot with a fresh ID. No appends. Stop on failure or deadline.

After the last safe step, verify the expected host and a Ready Node, remove
only the owned scheduling block, then wait for moved workloads and settle time
before conditionally releasing the matching attempt. On recovery timeout,
hold the reservation. Confirmed power-off and successful offline `AgentReset`
release ownership but stay charged until restored or retired.

## Adoption and validation

1. Observe decisions alongside today's checks, without authorizing work.
2. Pilot one single-step operation in an opted-in Site. Settle old work and
   disable every unfenced path first. Freeze the old annotation writer, import
   its markers and holds without removing protection, then transfer exclusive
   write access. Reverse the handoff only after admissions stop and claims settle.
3. Add capable executors, then bounded shared drains. Keep ACL updates standalone
   to protect Nebraska's grant deadline. Arm stage and finalize separately.
   The current Trident contract lacks execution fencing and durable cancellation.
   Enforcement needs external Trident support at finalize and resume; exclude
   ACL updates until then.

Race two leaders for one host and two hosts for one slot. Crash on both sides
of arming, delete the requester, then deliver a delayed finalize after takeover:
assert either continued protection or rejection, never an unguarded reboot.
Pause a drain writer mid-eviction, lose a reboot response, replace a suspended
child's VM, and race autoscaler retirement with a mixed-version handoff. Check
for no duplicate action, early slot return or gap in hold protection.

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
