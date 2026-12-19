---
title: "centerpivot Reference"
weight: 9
description: "How centerpivot updates Azure Container Linux nodes from Nebraska: the update lifecycle, update slots, holds, settings, and everything it reads and writes."
---

## Overview

centerpivot keeps a policy's Azure Container Linux (ACL) nodes up to date. ACL
updates with an A/B update: the node writes the new OS into the copy it isn't
running, restarts into it, and keeps it if it boots. Nebraska, the update
server ACL uses, says which version each node should run. centerpivot decides
when each node updates. For each node, it asks Nebraska, as the node, whether a
newer version is ready. When one is, it moves the node's workloads elsewhere,
asks the node's `trident-acl-agent` to install the version, and checks that the
node came back healthy on it. It limits how many of a policy's nodes are out of
service at once, and it stops when an update goes wrong.

The name comes from center-pivot irrigation, common on Nebraska's farms, which
waters a field one section at a time.

For step-by-step setup, see the
[centerpivot guide](https://unbounded-cloud.io/guides/centerpivot/).

### Parts

| Part | Where it runs | What it does |
|---|---|---|
| `centerpivot` | A Deployment in `unbounded-system`: two replicas, one active through leader election, never on a node it updates | Hands out update slots, and takes each node through its update. |
| `centerpivot-node-info` | A DaemonSet on every managed node | Publishes the node's Nebraska identity in its `agent-info` annotation. |
| The host agent's part | Inside `unbounded-agent`, on each ACL host | Shows the node its host's machine ID, and configures `trident-acl-agent` on managed nodes. |
| `trident-acl-agent` | Ships with ACL, on the host | Carries out the update requests centerpivot writes, through Trident, and writes back their status. |

The Unbounded operator installs `centerpivot`, `centerpivot-node-info`, their
RBAC, and their admission policies while at least one Site enables centerpivot,
and keeps them available for cleanup during shutdown.

```mermaid
flowchart TB
    Nebraska[("Nebraska")]
    subgraph cluster["Kubernetes cluster"]
        Service["centerpivot<br/>2 replicas, 1 active"]
        API[("Kubernetes API<br/>Nodes and Machines")]
    end
    subgraph aclnode["Each managed ACL node"]
        Agent["trident-acl-agent<br/>on the host"]
        Info["centerpivot-node-info<br/>DaemonSet pod"]
        Trident["Trident"]
    end

    Service -->|"1. update check, as the node"| Nebraska
    Service -->|"2. taint, drain, update request"| API
    API -->|"3. the agent reads the request"| Agent
    Agent -->|"4. update check, download"| Nebraska
    Agent -->|"5. stage, finalize, commit"| Trident
    Agent -->|"6. statuses"| API
    Info -->|"agent-info"| API
```

## What centerpivot is responsible for

| Who | Decides or does |
|---|---|
| centerpivot | When each node updates; how many of each policy's nodes are out of service at once; moving workloads off a node before it restarts; checking that the node came back on the new version; stopping updates after a failure; ending every Nebraska grant it starts. |
| Nebraska | Which version each group of nodes gets, in which order groups get it, how fast the fleet moves across every cluster that uses a group, and turning a group's updates off. |
| `trident-acl-agent` and Trident | Downloading the image and checking its checksum, writing it into the unused copy, restarting into it, committing it or falling back to the old copy, and reporting progress and the update's end to Nebraska. |

centerpivot doesn't:

1. Choose versions or publish images. It sends Nebraska only what a node's own
   agent would send: update checks, and the events that end an update.
2. Update a node unless it's labeled managed, has exactly one Machine, runs ACL,
   and runs its node stack in an nspawn machine.
3. Roll back a version a node has committed.
4. Upgrade Kubernetes or the node's rootfs. That's a
   [MachineConfiguration change and a rebuild](https://unbounded-cloud.io/guides/operations/node-operations/#node-recreation).
5. Force pods off a node. It evicts them through the eviction API, so
   PodDisruptionBudgets always apply.

## How Nebraska grants updates

A node checks for an update by sending Nebraska its instance ID, its current
version, its architecture, an app ID, and a track. Nebraska maps the track to a
group of the app. The group follows a channel, which points at a package
version, and has rollout settings: an update timeout, a limit on updates per
period, office hours, and safe mode.

1. **A check is a grant.** If the group's version is newer than the node's, and
   the rollout settings allow it, Nebraska answers with the update and records a
   grant for the node at once. The grant counts against the group's limits, in
   every cluster that uses the group, until the node reports the update finished
   or failed.
2. **A repeat check while granted,** before the node reports any progress, gets
   the update again without taking another place in the group's limits. Nebraska
   works out the version again from the group's current channel, so if the
   channel moved in between, the repeat check gets the new version.
3. **Once the node reports download progress,** Nebraska answers further checks
   with "update in progress" until the node reports the update finished or
   failed.
4. **Floors.** If the channel has floor versions, a grant is for the next floor
   above the node's version, not the channel's version, so reaching the
   channel's version can take several updates.
5. **Timeouts.** A grant that stays open longer than the group's update timeout
   counts as timed out. In safe mode, enough timed-out updates turn the group's
   updates off, in every cluster that uses it.
6. **Versions are semver.** Nebraska compares versions as semver, which ignores
   build metadata after a `+`.
7. **The end of an update can take the next grant.** After the restart,
   `trident-acl-agent` reports the update finished and checks for an update in
   the same request. Nebraska records the end first, then answers the check, so
   if the node reached a floor, or the channel moved during the update, that
   check takes the node's next grant.
8. **Some refusals show that no grant is open; others show nothing.** Nebraska
   applies the group's rollout policy only to a node with no update granted or
   in progress, so a refusal under it shows the node has none open: updates
   turned off (including outside office hours), the per-period limit, the limit
   on updates in progress, the limit on timed-out updates, or a failure to read
   the group's update statistics. Its other refusals, such as a failure to
   register the node or find its group, come before it looks at the node, and
   show nothing about what the node has.
9. **An answer can accept a check without offering an update.** Nebraska can
   grant an update and then fail to describe its package, answering with an
   error in the update check while the app's status is "ok". That check may
   hold a grant.

### Why centerpivot takes a slot before it checks

Because a check is a grant, whoever checks must act on the grant right away. A
node granted an update and then left waiting for its turn would keep the grant
open until Nebraska's timeout, holding a place in the group's limits in every
cluster, and in safe mode counting toward turning the group off. So centerpivot
gives a node an [update slot](#update-slots-and-maxunavailable) first, and only
then sends its check. When Nebraska has nothing new, the node gives the slot
back at once, so a pass over a policy with no update is a series of quick checks.

### Checking as the node

centerpivot sends each check exactly as the node's `trident-acl-agent` would:
the same instance ID, version, app ID, and track, and the node's architecture,
`amd64`, or `aarch64` for an `arm64` node. So Nebraska sees one instance per
node, and when the agent checks during the stage, it finds the grant
centerpivot took. Nebraska records the address the check came from as the
instance's until the agent's next check.

centerpivot never sends pings or progress events. It sends only:

1. update checks;
2. the "update failed" event, to [end a grant](#ending-grants); and
3. the "update finished" event, for an update whose end the agent's own report
   didn't deliver (see [The check after the restart](#the-check-after-the-restart)).

## Node identity

To check as a node, centerpivot needs two facts only the host knows: the
node's Nebraska instance ID, and the version its agent reports. They're in the
Node's `centerpivot.unbounded-cloud.io/agent-info` annotation:

```json
{
  "schemaVersion": "1.0",
  "machineId": "ebb9a2bb-9365-d34e-133f-8da0664e7366",
  "currentVersion": "3.20261129.1"
}
```

| Field | Meaning |
|---|---|
| `machineId` | The instance ID `trident-acl-agent` sends Nebraska, derived from the host's `/etc/machine-id` the way the agent derives it. It stays the same across the A/B switch. It isn't the Node's `status.nodeInfo.machineID`, which belongs to the nspawn machine kubelet runs in. |
| `currentVersion` | The `IMAGE_VERSION` from the host's os-release, when it's strict semver. Left out otherwise, and a node without it is never checked. |

The `centerpivot-node-info` pod on each managed node reads the host's machine
ID, which the host agent binds into the node's nspawn machine at
`/run/unbounded/host/machine-id`, and the host's os-release, which
systemd-nspawn binds at `/run/host/os-release`. It looks every minute, and
writes the annotation when either value changed. After a restart, it may
publish the new version a little after the agent reports its commit, so
centerpivot waits for it rather than reading it once.

## The update lifecycle

centerpivot keeps each node's state in its Machine's
`centerpivot.unbounded-cloud.io/state` annotation, so it survives the Node being
deleted to rebuild it. A Machine without the annotation is Idle.

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Checking: due, and a slot is free
    Checking --> Idle: can't drain, Node changed, or no usable grant
    Checking --> Staging: Nebraska grants a newer V
    Staging --> Draining: stage Success
    Staging --> Staging: refused, then granted a different upgrade
    Staging --> Idle: already at V, stage failed, or Node rebuilt
    Draining --> Finalizing: pods moved, and time left
    Draining --> Idle: drain deadline, no time left, or Node rebuilt
    Finalizing --> Restarting: finalize Success or commit reported
    Finalizing --> Recovering: already at V
    Finalizing --> Idle: finalize failed or nothing staged
    Restarting --> Recovering: commit Success, runs V, Ready
    Recovering --> Idle: workloads recovered, settle time passed
    Staging --> Held: no status, too slow, refused, 3rd attempt, or Node gone
    Draining --> Held: 3rd attempt, or Node gone
    Finalizing --> Held: no status, too slow, agent error, 3rd attempt, or rebuild timeout
    Restarting --> Held: boot failed, or deadline (stops the app)
    Recovering --> Held: workloads didn't recover (stops the app)
    Held --> Idle: a person clears the hold
```

### Phases

| Phase | What centerpivot does | How it ends | Deadline, and what happens at it |
|---|---|---|---|
| Idle | Nothing. After an update that stopped once its drain began, it keeps the node's slot until the workloads the drain moved recover and the settle time passes. | The node is due and gets a slot: Checking. | `recoveryDeadline`, for moved workloads: it gives the slot back anyway, with a `WorkloadsNotRecovered` Event, and no hold. |
| Checking | First, it records the time, and checks that the node can be checked: an `agent-info` with a version, an app, a track, and a supported architecture. It runs the [drain check](#moving-workloads), and reads the policy's CA. Then it records the check it's about to send, and on its next pass sends it. | A grant of a newer version V: Staging. Anything else gives the slot back: Idle. See [Checking's outcomes](#checkings-outcomes). | None. |
| Staging | Writes a `stage` request for V. The agent checks Nebraska itself, finds the same grant, and downloads V into the unused copy while the node keeps running. | `Success`: it records the workloads on the node, then Draining. `AlreadyAtTarget`: Idle, ending the grant. `InvalidRequest`: it repeats the grant's own check and stages a different target only if it's an upgrade, keeping the grant's original time; otherwise it holds the node and ends the grant. Any other final status: Idle, counting an [attempt](#attempts). | No status within `statusDeadline`, or no final status within 20 minutes plus `statusDeadline`: holds the node. |
| Draining | Taints the node with `centerpivot.unbounded-cloud.io/updating:NoSchedule`. Once the taint is on, it evicts the node's pods, every 10 seconds, until only DaemonSet and static pods are left. A pod of a workload not on the node at the stage has its workload recorded first, before any of its pods are evicted. | All pods moved, and the grant has time left for the finalize and the restart: it writes a `finalize` request, then Finalizing. | `drainDeadline`, or too little of the grant's time left: removes the taint, Idle, counting an attempt, with a `DrainDeadline` Event for a missed deadline. |
| Finalizing | Waits while the agent sets the node to start from the new copy, and restarts it. | `Success`, or a commit status, if the node restarted before its finalize status was seen: Restarting. `AlreadyAtTarget`: Recovering, ending the grant, since nothing reports this update to Nebraska. `NotStaged` or `OperationFailed`: removes the taint, Idle, counting an attempt. Any other final status: holds the node, keeping the taint. | No status within `statusDeadline`, or no final status within 10 minutes plus `statusDeadline`: holds the node, keeping the taint. |
| Restarting | Waits until the commit status is `Success`, `agent-info` shows V, and the Node is Ready. | All three: Recovering, with an `Updated` Event. A commit status of `TargetBootFailed`, or any other failure: holds the node, and stops its app. A finalize status replaced with a failure, with no commit: holds the node, keeping the taint. | `restartDeadline`: holds the node and stops its app. Without a final commit status it also keeps the taint and slot until the hold is cleared. |
| Recovering | Removes the taint, [confirms the update's end](#the-check-after-the-restart) with Nebraska, waits for the moved workloads to recover, then waits `settleTime`. | Both: Idle, and the slot is free. | `recoveryDeadline`, if the workloads haven't recovered: holds the node, and stops its app. |
| Held | As Idle, but the node isn't checked. It keeps its taint if the hold keeps it, and with it its slot. If the node was held after its `finalize` was requested and later restarts into V anyway, it ends any grant the agent's report took (see [A late restart](#a-late-restart)). | A person [clears the hold](#clearing-a-hold). | `recoveryDeadline`, for moved workloads: as Idle, but a node that keeps its taint keeps its slot. |

The status deadlines, and the stage and finalize deadlines, count from when the
request was written; every other deadline counts from when the node entered its
phase. Where a failure counts an [attempt](#attempts), the third holds the node
instead of returning it to Idle. An Idle or Held node carries no update request,
so an agent that starts late finds nothing to do. While the node uses a slot or
is held, its Node also carries the annotations that keep Karpenter and the
Cluster Autoscaler from removing it (see
[Karpenter and the Cluster Autoscaler](#karpenter-and-the-cluster-autoscaler)).

If the Node is rebuilt during an update, see
[Rebuilds](#rebuilds).

### Checking's outcomes

Every outcome but a grant of a newer version gives the slot back. On every
check, including repeats, centerpivot stages only strict semver versions newer
than both the version checked and the version `agent-info` now shows. Build
metadata after `+` doesn't count. When the check is sent for the first time:

| Outcome | centerpivot | The state's `reason` |
|---|---|---|
| Nebraska has no update | Nothing to end. | empty |
| Nebraska refused the check, for any reason | Nothing to end: Nebraska refuses only before it grants anything. | `Nebraska refused the update check: ...`, with Nebraska's status |
| Nebraska grants an older, equal, or invalid version | Ends the grant. | `Nebraska didn't offer a newer semver version` |
| Nebraska has an update in progress for the node, from an update interrupted earlier | Ends it. | `Nebraska had an update in progress for the node, which is ended` |
| Nebraska accepts the check without offering an update the node can use | Ends whatever grant the check may hold. | `Nebraska's answer to the update check offered no update the node can use, though it may have granted one, which is ended: ...` |
| The node can't be checked | Nothing to end; no check is recorded. | Why, such as `the node has no centerpivot.unbounded-cloud.io/app label, and the policy has 2 apps` |
| The drain check fails | Nothing to end; no check is recorded. A `DrainBlocked` Event. | `the node can't be drained now: ...` |
| The policy's CA ConfigMap is missing or holds no certificate | Nothing to end; no check is sent. A `NebraskaCAUnusable` Event, when it's found before the check is recorded. | `Nebraska can't be reached: ...` |
| The check never reached Nebraska's Omaha endpoint: the name didn't resolve, the connection or TLS failed, an HTTP 4xx came back, or a body that's plainly not an Omaha response, such as a web page or JSON | Nothing to end. A `NebraskaUnreachable` Event. | `the update check didn't reach Nebraska: ...` |
| Any other failure, which may have reached Nebraska, including an empty or unreadable answer, or one longer than 1 MiB, which may be Nebraska's answer cut short | Ends whatever grant the check may have taken. | `the update check failed: ...` |

The node is next due `checkInterval` after this check, or later if a
[compatibility retry](#newer-agents-and-controller-outages) is pending.

centerpivot records the check and the Node UID before sending it. Before each
send it verifies the Node UID and the host's `machineId` in `agent-info`.
If either can't be verified, it returns to Idle. A check known to be unsent
leaves no grant to end. Otherwise it ends any possible grant using the
original identity.

If the pass that sent the check can't write the result, or a new leader takes
over in between, the check is sent again for the same Node and host.
Nebraska answers a repeat with the same grant, and
centerpivot keeps the recorded time, which is no later than Nebraska's. But the
earlier send may have taken a grant whatever the repeat's answer, so a check
that may have been sent before trusts only an answer that shows Nebraska has no
grant open for the node: no update, or a refusal under the group's rollout
policy (see [How Nebraska grants updates](#how-nebraska-grants-updates),
item 8). Any other outcome, including a check that doesn't reach Nebraska, a
refusal before Nebraska looks at the node, or a missing CA, ends whatever grant
the earlier send may have taken.

### Attempts

These count as a failed attempt at version V on a node:

1. a `stage` that ends with any final status other than `Success`,
   `AlreadyAtTarget`, and `InvalidRequest`, such as `OperationFailed` or
   `AgentInternalError`;
2. a `finalize` that ends with `OperationFailed` or `NotStaged`;
3. a drain that misses its deadline, or is left with too little of the grant's
   time;
4. pods that still can't be listed when the stage deadline passes.

The third failed attempt at one version holds the node. The count starts over
when Nebraska grants a different version, when the node turns out to already
run V, and after an update that finishes.

### The check after the restart

When the node comes back on V, its agent has already reported the update
finished to Nebraska, in the same request as a check of its own (see
[How Nebraska grants updates](#how-nebraska-grants-updates), item 7). Before it
gives the slot back, centerpivot confirms how Nebraska recorded the update's end,
with one more check as the node, at V. It records the check before sending it,
as in Checking.

| Nebraska answers | What it means | centerpivot |
|---|---|---|
| No update, or a refusal under the group's rollout policy | Nebraska recorded the end, and has no grant open for the node. | Nothing more. |
| A grant | The agent's report took the node's next grant, which nothing would finish. | Ends it, with a `NextGrantEnded` Event. The node is checked again when it's due. |
| An answer that accepts the check without offering an update | Nebraska may have granted the node its next update. | Ends it, as for a grant, with a `NextGrantEnded` Event. |
| Update in progress | The agent's report didn't reach Nebraska. | Reports the update finished itself, with an `UpdateReported` Event. |
| Any other refusal, or no answer | Nebraska didn't look at the node, or the answer was lost. | Tries again at each pass while Recovering. If it still hasn't had an answer that settles it when Recovering ends, it ends whatever grant the check may have taken. |

Trying again after a refusal under the rollout policy would take the next
version's grant once the limit lifted, and ending that would record a failure
of the version, so centerpivot takes that refusal as settling it.

## Moving workloads

centerpivot drains with the rules of `kubectl drain --ignore-daemonsets`:

| Pods | The drain |
|---|---|
| Static pods | Skips them. |
| DaemonSet pods | Skips them. They stop when the node restarts, and start again with it. |
| Pods with `emptyDir` data | Refuses, unless `deleteEmptyDirData` is set, like `--delete-emptydir-data`. |
| Pods with no controller | Refuses, unless `movePodsWithNoController` is set, like `--force`. |
| Every other pod | Evicts it through the eviction API, so PodDisruptionBudgets apply, with its own grace period. Evictions a budget refuses are asked again until the drain deadline. |

centerpivot marks the node with its own `NoSchedule` taint rather than
cordoning it, so it never removes a cordon someone else set.

**The drain check.** Before it checks Nebraska, centerpivot checks that the node
could be drained now: the rules above, and a server-side dry-run eviction of each
pod it would move. If not, it gives the slot back with a `DrainBlocked` Event,
and takes no grant. A drain can still miss its deadline after the check passes,
as when a budget changes in between; that ends the grant at once and counts an
attempt, and the update downloads again at a later check.

**Recovery.** When the stage succeeds, centerpivot records how many pods of each
workload on the node are available: Deployments (through their ReplicaSets),
StatefulSets, and ReplicaSets with no Deployment. Pods of other controllers
aren't tracked. A workload has recovered when it has at least as many pods
available as it had then, or as many as it now wants, if that's fewer, as after
a scale-down. A workload that's been deleted has recovered. Once every workload
has recovered, centerpivot waits `settleTime` without looking at them again: a
dip during the settle time isn't the update's doing.

If centerpivot can't read a workload's availability, it retries the read.
Once it saves the confirmation result on the Machine, these retries don't
repeat the check. If the Machine write conflicts, centerpivot may repeat
the check and take the next grant, which it then ends.

If the read still fails past `recoveryDeadline`, centerpivot takes the same
action as for a workload that hasn't recovered. The hold reason or
`WorkloadsNotRecovered` Event says it couldn't verify recovery. The controller
logs the read error.

For applications, this means:

1. Two or more replicas and a PodDisruptionBudget keep an application available
   through updates. With one replica, it's out of service while its pod starts
   elsewhere, once per update of its node.
2. Pods with `emptyDir` data or no controller keep their node from updating
   until the matching setting is on, and so does a budget that never allows an
   eviction. The `DrainBlocked` Event, and the reason in the Machine's state,
   name them.

## Update slots and maxUnavailable

Each policy has `maxUnavailable` update slots. A node takes a slot just before its
update check, and keeps it until its update ends. An update that stops after
its drain began keeps the slot until the workloads it moved recover and the
settle time passes, as one that finishes does, so the next node's drain doesn't
add to them. If they don't recover by `recoveryDeadline`, it gives the slot back
anyway.

### Which nodes count

The Machine label `centerpivot.unbounded-cloud.io/policy` enrolls a host and
selects its availability budget. Network labels, Site membership and Node
registration settings do not select policies. A missing Node still counts.
A Machine moved during an update counts against both groups until recovery.
If several Machines name one Node, the controller does not act on it. It
counts once per affected group. Correct the mapping to resume cleanup.

### How many slots

| `maxUnavailable` | Slots |
|---|---|
| unset | 1 |
| A signed 32-bit integer, such as `2` | That many. A negative number gives none. |
| A whole percentage from `"1%"` to `"100%"`, such as `"25%"` | That share of the policy's managed nodes, rounded down, and at least 1. |
| `0` or `"0%"` | None. No new update starts; updates under way finish. |

Use an unquoted integer or a quoted whole percentage. Invalid settings
prevent reservations in that policy.

### What counts as unavailable

Every managed node of the policy that's unavailable for any reason uses one slot,
counted once:

1. its update is under way, from Checking through Recovering;
2. its update stopped after its drain began, and the workloads it moved haven't
   recovered, or the settle time since hasn't passed;
3. it's held with its taint, or its Node still carries the updating taint,
   even if its Machine is already Idle;
4. its Node isn't Ready;
5. its Node is unschedulable, as when someone cordoned it;
6. its Node doesn't exist, as while it's rebuilt;
7. its Machine is being deleted;
8. its Machine has an unfinished MachineOperation. An operation that's held
   until its turn in a selector rollout doesn't count, since it doesn't run
   until the rollout releases it.

The free slots are the policy's slots minus its unavailable nodes. So
`maxUnavailable` bounds every node out of service, not just those centerpivot is
updating: a policy with one slot and one cordoned node starts no update until the
node is back. A node held with its taint uses a slot until the hold is cleared,
so if one failure holds node after node, each policy stops with its slots used,
rather than drain every node in turn.

An enrolled Node without verified identity or without the node-info selector
uses capacity even before its first update. A paused, healthy Node does not.

### Who gets a free slot

A node is due for a check when it's Idle, has no grant left to end, isn't
unavailable or paused, has an `agent-info` with a version, and was last checked
longer ago than `checkInterval`, or never. Free slots go to due nodes in this
order:

1. nodes labeled `centerpivot.unbounded-cloud.io/canary=true`;
2. then the node checked longest ago;
3. then by name.

centerpivot gives out slots every 30 seconds, and as soon as one frees.

Each policy allows 30 reservations per rolling minute by default.
A ConfigMap policy can set `maxStartsPerMinute` to a positive
integer (default 30). Editing only this rate leaves existing checks intact.
Each Machine can reserve only once a minute.
The Machine records the reservation, so returning a slot, waking the
scheduler or electing a new leader doesn't refill the budget. Deleting the
Machine or clearing its state removes its history.

Within a policy, each application has its own probe limit. An
unresolved incompatible stage response or an unanswered stage counts as a
probe failure. When at least three Machines are affected and failures make
up at least 20% of recent outcomes, the app slows to one check or stage at
a time and one new check per minute. Count at most one such failure and
one successful stage per Machine over the last hour.
Each Machine with a successful stage after the latest failure adds one
to both limits until the normal start rate returns. A new failure resets
this recovery. Evidence expires after an hour. These limits only affect
new reservations. Check agent configuration and annotation prefixes when
the group enters probe mode.

A due node gets no slot while:

| Situation | `centerpivot_updates_blocked` reason |
|---|---|
| A hold stops the node's app, in any policy | `held` |
| A [grant left to end](#a-nebraska-that-doesnt-answer) blocks the policy's Nebraska URL | `ending_grants` |
| An enrolled Node lacks verified identity or selection | `missing_identity` |
| A Machine record needs repair | `invalid_state` |
| The policy's settings aren't valid | `invalid_settings` |
| Unavailable nodes use every slot | `unavailable`, when none of them is updating |
| New checks would exceed the rate limit | `rate_limit` |
| Repeated incompatible or unanswered requests limit new checks | `probing` |

## Holds

When an update goes wrong in a way centerpivot can't fix by trying again,
it holds the node: it stops checking for it, ends its grant, and records why in
the Machine's state, until a person looks. There are two kinds.

| | Node hold | App hold |
|---|---|---|
| Why | The update stopped without evidence that the version is bad. | The node failed to come back healthy after finalize, or its workloads didn't recover, so the version may be bad. |
| Stops | Only that node. | Every node of the app, in every policy. |
| The state | `heldApp` is empty. | `heldApp` names the app ID. |
| Condition | Named in `CenterPivotReady`'s message, which stays `True`. | `CenterPivotReady` turns `False`, with reason `UpdatesHeld`. |

An app is its app ID, compared regardless of case, as Nebraska compares it.
Policies that name one app ID share its holds, even when they name different
Nebraska URLs, so a bad version found through one server stops at the others
too. Give rollouts that should fail independently their own app IDs.

Removing a policy does not clear a recorded hold.
centerpivot checks for app holds again before draining, evicting pods and
authorizing finalize. A hold stops that work, ends the grant and lets moved
workloads recover without counting an installation attempt. Nebraska still
records a failed grant. Once finalize
is recorded, the host may already be rebooting. centerpivot continues to
watch it. Stopping the controller prevents further evictions and requests,
but cannot cancel a request already published to a Node.

### Why a node is held

| What happens | Hold | Taint |
|---|---|---|
| The agent doesn't answer the `stage` within `statusDeadline`, or doesn't finish it within 20 minutes plus `statusDeadline` | Node | Removed |
| The agent refuses the `stage` with `InvalidRequest`, and the repeat check offers no different upgrade | Node | Removed |
| The agent doesn't answer the `finalize` within `statusDeadline`, or doesn't finish it within 10 minutes plus `statusDeadline` | Node | Kept |
| The `finalize` ends with `AgentInternalError` or `InvalidRequest` | Node | Kept |
| `AlreadyAtTarget` is not confirmed by the operation deadline | Node | Kept after drain |
| The agent replaces a successful `finalize` status with a failure, with no commit: the restart failed | Node | Kept |
| The third failed [attempt](#attempts) at one version | Node | Removed |
| The Node is gone past `restartDeadline` in Staging or Draining | Node | Removed |
| The Node is gone or rebuilt in Finalizing and the [rebuild deadline](#rebuilds) passes without a matching commit status | Node | Kept |
| The rebuilt Node reports commit `InProgress` at that deadline | App | Kept |
| The state annotation can't be read | Node | Removed |
| The commit status is `TargetBootFailed`: the node fell back to its old copy | App | Removed |
| The commit status is another recognized failure | App | Removed |
| The agent reports an incompatible commit outcome | Node, retaining the slot | Kept unless a compatible status reports an unfamiliar code and the same host is Ready at the exact target |
| Restarting times out without a final commit status: the Node is gone, the status is missing, or it's `InProgress` | App | Kept |
| The commit succeeded but independent health checks still fail after the confirmation window | App | Removed |
| The workloads moved off the node haven't recovered by `recoveryDeadline` | App | Removed |

A node keeps its taint when it may start from the new copy at its next
restart. It stays drained and free of new pods, so it's out of service, and it
keeps its policy's update slot until the hold is cleared. Any held node that was
drained keeps its slot until the workloads it moved recover. An app hold after
the workloads didn't recover gives its slot back at once. Every held node keeps
the annotations that keep Karpenter and the Cluster Autoscaler from removing it
until the hold is cleared (see
[Karpenter and the Cluster Autoscaler](#karpenter-and-the-cluster-autoscaler)).

### A late restart

A node held after its `finalize` was requested, before its commit status was
final, as at the restart deadline or when the agent stopped answering the
finalize, may still restart into the new version later: `trident-acl-agent`
resumes a finalize it began when it starts again, whether or not the Node still
carries the request. The agent's report of the update's end then carries an
update check that can take the node's next grant, which nothing would finish.

So while such a node is held, its state keeps the node as Nebraska would know it
at the new version, as `lateReport`. Once a commit status answering that
finalize reports `Success`, centerpivot ends any grant the report took, once,
with a `LateUpdateEnded` Event. It sends only the failure event, which can't
take another grant, and gives it the policy's whole `updateTimeout` from then.
The node stays held. A node held once its commit status was final, as after a
failed boot, keeps no `lateReport`: no later commit follows, and the agent
reports the update's end before its commit status, so ending the update's own
grant ends any grant that report took. Nor does a node held once it runs the
new version, as when its moved workloads don't recover: its check after the
restart, ended if it wasn't answered, deals with that grant.

### Clearing a hold

A person clears a hold by removing the Machine's state annotation:

```bash
kubectl annotate machine <machine> centerpivot.unbounded-cloud.io/state-
```

centerpivot then removes its taint, and the autoscalers' annotations it set,
from the Node, and treats the node as Idle and never checked: its next
update uses new request IDs, and its attempts start from zero. centerpivot never
clears a hold itself. A node hold needs a person to fix what kept the update
from running. An app hold needs a person to decide about the version: after a
fallback, Nebraska may already list the update as finished, and would offer the
same version again.

The state also records a grant centerpivot is still ending, until Nebraska
acknowledges it, and the workloads the drain moved that haven't recovered.
Clearing a hold before then forgets them: Nebraska counts the grant as timed out
once its group's update timeout passes, and the node's slot is given back
before the workloads recover. `CenterPivotReady`'s message says what a held
node is still waiting for.

Only centerpivot may set or change the state annotation. Anyone allowed to
update Machines may remove it.

## Ending grants

When an update stops without finishing, centerpivot ends its grant itself. As
the node, it sends Nebraska the event `trident-acl-agent` sends when an update
fails, "update complete" with an error result, repeating the app, track,
instance ID, and version of the check that took the grant. Nebraska then counts
the update as failed rather than in progress, and the node's next check may be
granted again. The node keeps running its current version, and the next update
overwrites anything staged.

1. **It works whatever the agent did.** Nebraska accepts the event from the
   grant until the update finishes or fails, so it ends a grant the agent never
   started, as well as one the agent left partway.
2. **It's safe to repeat.** Nebraska ignores the event when no update is in
   progress, as when the agent already reported the failure.
3. **It's recorded first.** The state records the grant to end, as `endGrant`,
   before the event is sent, and keeps it through Idle and Held, trying again at
   each pass until Nebraska acknowledges it. Nebraska acknowledges every event
   it reads, so the acknowledgment confirms only that Nebraska knew the app and
   track. The node gets no slot until then.

centerpivot ends a grant when:

| Situation | Also |
|---|---|
| A `stage` or `finalize` fails | Counts an attempt, or holds the node. |
| A drain misses its deadline, or too little of the grant's time is left | Counts an attempt. |
| The agent doesn't answer or finish a request in time | Holds the node. |
| A [rebuild](#rebuilds) stops the update, or the Machine is being deleted | |
| The node is held for any reason | |
| The check finds an update in progress or offers no usable upgrade despite a possible grant | |
| The update check fails after it may have reached Nebraska | |
| A check that may have been sent before gets an answer that doesn't show Nebraska has no grant open for the node | See [Checking's outcomes](#checkings-outcomes). |
| The agent reports `AlreadyAtTarget` | |
| The check after the restart finds that the agent's report took the next grant, or may have, or still hasn't had an answer that settles it when Recovering ends | See [The check after the restart](#the-check-after-the-restart). |
| A node held after its `finalize` was requested restarts into the new version later | A `LateUpdateEnded` Event. The node stays held. See [A late restart](#a-late-restart). |

### A Nebraska that doesn't answer

A grant Nebraska never acknowledges ending, as on a server that's gone, is let
go once it's older than the policy's `updateTimeout`, with a `GrantNotEnded`
Warning Event. That's a local cutoff: the policy's `updateTimeout` is no longer
than the group's update timeout, so Nebraska may count the grant as in progress
a while longer, until it counts it as timed out at its own timeout. If the
node's next check reaches the same server first, it finds the update still in
progress and ends it. So a grant that can't be ended doesn't keep its node, or a
deleted Machine, waiting for good.

A pending grant blocks starts using the same Nebraska URL even after the
original policy is removed. If a duplicate Machine mapping prevents cleanup,
it stops blocking other Machines after the saved `updateTimeout`. The grant
and finalizer stay on the Machine until the mapping is corrected.
If centerpivot hasn't been able to end a grant for 10 minutes,
`CenterPivotReady` turns `False` with reason `GrantsNotEnded`, naming the
Machine and the Nebraska's host.

centerpivot doesn't wait on a Nebraska that isn't answering. Each request has
30 seconds, and 5 to connect and set up TLS. A server that didn't answer isn't
sent requests for 10 seconds, doubling each time it still doesn't, up to 5
minutes; requests in that time fail at once. Several nodes are taken care of
at once, so one slow server doesn't hold up other nodes' deadlines.

### What Nebraska records

Each grant centerpivot ends is recorded in Nebraska as a failed update of that
node, including those that say nothing about the version, such as a blocked
drain. This matters for two Nebraska features:

1. **`DisableUpdatesOnFailedRollout`**, a Nebraska server option, turns a
   group's updates off when the first node to try a version reports a failure.
   One blocked drain could then stop the group in every cluster. Upstream
   Nebraska leaves it off; keep it off.
2. **Safe mode** allows one update at a time until one node has finished or
   failed an update to the group's version. An ended grant counts as that
   attempt, so it can lift safe mode's one-at-a-time limit before any node has
   booted the version. That includes a grant the agent's report took after the
   restart, which Nebraska records as a failed update of the next version.

### Independent installation

Use a cluster with the `unbounded-cloud.io/v1alpha3` Machine CRD, a namespace
for centerpivot, and a controller image available to both the control plane
and workers. Each worker needs a Machine with the same name as the Node or
an explicit `spec.kubernetes.nodeRef.name`. The host owner configures Trident
and supplies the host files `/run/unbounded/host/machine-id` and
`/run/host/os-release` to node-info. Use a checkout matching the image.
Check for an existing `centerpivot` ClusterRole and `centerpivot-node-restriction`
admission policy first. Both installation paths use the same cluster-wide
resources, even in different namespaces. Install centerpivot only once.

Use a `policies.yaml` document as in the setup guide. Start with
`maxUnavailable: 0`. From the repository root, render a fresh directory:

```bash
go run ./cmd/centerpivot/internal/render --policies policies.yaml \
  --image "$IMAGE" --namespace unbounded-system \
  --node-info-selector 'example.com/worker=true' \
  --trident-prefix updates.example.com --output-dir bin/centerpivot-direct
kubectl apply -f bin/centerpivot-direct/00-admission.yaml
```

Check that the policies and bindings are active before granting access. For
the initial installation only, create the administrator's ConfigMap separately:

```bash
kubectl -n unbounded-system create configmap centerpivot-config --from-file=policies.yaml
kubectl apply -f bin/centerpivot-direct/
kubectl -n unbounded-system rollout status deployment/centerpivot
```

Set a single Node label for node-info at kubelet registration, including on
replacement Nodes. The controller runs on other nodes. If selection is lost
after a successful commit on a Ready Node, centerpivot cannot verify the
installed version. It holds that Node with its taint and slot after the
verification window. With the Unbounded host agent, keep the managed label
to enable Trident even when using a different selector for node-info.
The defaults are `centerpivot.unbounded-cloud.io/managed=true` and the
`centerpivot.unbounded-cloud.io` Trident prefix. Omit `--machine-operations`
unless the cluster provides the MachineOperation API. With that flag, an
error listing operations prevents new slots. Without it, the host owner
coordinates other maintenance with updates.

Verify the admission policies and bindings before enrolling Machines. Label
the Machines, check the reported identities and versions, then increase the
budget in `centerpivot-config`. Apply budget and track edits there directly.
To change sources, pause admissions and render again from the current
administrator document. If updates remain, save the current permissions and
pass `--retain-sources-from previous-control.json` when rendering:

```bash
kubectl -n unbounded-system get configmap centerpivot -o jsonpath='{.data.control\.json}' >previous-control.json
```

The previous pairs allow outstanding work only. Render without that flag
once cleanup is complete. The renderer rejects invalid entries. Apply
admission first, then the rest. Source changes take effect live. Keep restrictions in place
until the workloads and service account permissions have been removed.
Keep the administrator's policy ConfigMap when removing the installation.

## Pausing and emergency stops

Set `maxUnavailable: 0` on one policy to stop new reservations and checks.
Removing the policy or its Machine label, or disabling the last enabling
Site, has the same cutoff. A stage already recorded on the Machine may
finish, including drain and reboot. The controller cannot replace it with
a new stage. The operator retains admission permissions for the old source
while outstanding work needs them. Independent installers must do the same.

For an incident, set `emergencyStop: true` at the root of `policies.yaml`,
alongside `policies`. This applies to every worker, including work from a
removed policy. It prevents new stage requests, drains, eviction rounds and
finalize authorizations. The controller ends interrupted grants and lets
moved workloads recover. A recorded finalize may already have reached the
host; even a recorded finalize whose Node patch failed can still be sent.
Observation and recovery continue. Clearing the switch does not clear
holds. An unreadable document blocks new disruption within the existing
deadlines. A valid document with `policies: []` instead allows staged work
to finish. Changes take effect when the controller reads them and cannot
undo an operation already in progress.

## Settings

The administrator owns `centerpivot-config` in the controller namespace.
Its `policies.yaml` key holds one document with a `policies` list. Each
entry needs a unique DNS label `name` and the settings below. A malformed
document stops new reservations. Semantic errors isolate individual policies.
The operator and installer derive allowed Nebraska URL and app ID pairs
from the same validated document. The `centerpivot` ConfigMap is separate
and belongs to the installer. Do not edit it to change rollout budgets.

The Machine records the policy revision when assigned a slot. An edit before
staging cancels that check and resolves any possible grant. A durable stage
keeps its CA reference, timing and drain settings through cleanup. A shorter
update timeout can reduce permission to disrupt. Keep the old CA available.

| Field | Default | Validation | Meaning |
|---|---|---|---|
| `name` | none | Required, unique DNS label. | The policy name used on Machines. |
| `maxStartsPerMinute` | `30` | Positive integer. | Maximum reservations per rolling minute across all applications in this policy. |
| `nebraskaURL` | none | Required. An `https` URL with a host. | Nebraska's update endpoint, such as `https://nebraska.example.com/v1/update`. |
| `apps` | none | Required: at least one, at most 32, with unique names. | The Nebraska applications the policy's nodes run, one for each image flavor, such as ACL with NVIDIA drivers and ACL with AMD drivers. |
| `apps[].name` | none | Required. Lowercase letters, digits, and `-`, at most 63 characters. | What a node's `centerpivot.unbounded-cloud.io/app` label calls the app. |
| `apps[].appID` | none | Required, not empty. | The app's Nebraska application ID. |
| `apps[].defaultTrack` | none | | The Nebraska track of the app's nodes without a `centerpivot.unbounded-cloud.io/track` label. A node with neither isn't updated. |
| `caConfigMap` | The image's certificates | | A ConfigMap in the namespace Unbounded's components run in, `unbounded-system` by default, whose `ca.crt` key holds the certificates that sign Nebraska's. While the ConfigMap it names, or its `ca.crt`, is missing, no node is checked, so no grant is taken that couldn't be ended. |
| `maxUnavailable` | `1` | A signed 32-bit integer or a whole percentage from `"0%"` to `"100%"` without leading zeros. | How many of the policy's managed nodes may be updating or unavailable at once. See [How many slots](#how-many-slots). |
| `checkInterval` | `1h` | A positive duration. | How often each node is checked for an update. |
| `updateTimeout` | `2h` | A positive duration, long enough for the deadlines below. | No longer than the update timeout of the nodes' Nebraska groups. Every update ends its grant at least 10 minutes before it. |
| `statusDeadline` | `5m` | A positive duration. | How long the node's agent has to answer a request. It has 20 minutes more to finish a stage, and 10 more to finish a finalize. |
| `drainDeadline` | `30m` | A positive duration. | How long one drain may take. |
| `restartDeadline` | `30m` | A positive duration. | How long a node has to come back running the new version after its finalize. |
| `recoveryDeadline` | `30m` | A positive duration. | How long the workloads moved off a node have to recover. |
| `settleTime` | `5m` | A positive duration. | How long to wait after the moved workloads recover before the slot is given back. |
| `deleteEmptyDirData` | `false` | | Lets the drain move pods with `emptyDir` volumes, losing their data, like `kubectl drain --delete-emptydir-data`. |
| `movePodsWithNoController` | `false` | | Lets the drain delete pods no controller recreates, like `kubectl drain --force`. |

The controller validates the settings before giving out slots. Check
`centerpivot_updates_blocked` with reason `invalid_settings` for errors.

### Fitting the deadlines into updateTimeout

An update holds its grant from centerpivot's update check until the agent
reports the update finished, after the restart. Each step before then has a
deadline:

| Step | Deadline | With the defaults |
|---|---|---|
| Stage | 20 minutes, the agent's own stage timeout, plus `statusDeadline` | 25 minutes |
| Drain | `drainDeadline` | 30 minutes |
| Finalize | 10 minutes, the agent's own finalize timeout, plus `statusDeadline` | 15 minutes |
| Restart | `restartDeadline` | 30 minutes |
| Margin | 10 minutes | 10 minutes |
| **Total** | must be no more than `updateTimeout` | 110 minutes, within the default 2 hours |

In other words, `updateTimeout` must be at least 40 minutes, plus twice
`statusDeadline`, plus `drainDeadline` and `restartDeadline`. The controller
refuses a policy whose settings don't fit. So every update ends its grant
at least 10 minutes before Nebraska would count it as timed out, as long as
`updateTimeout` is no longer than the group's update timeout.

As a check, before it writes `finalize`, centerpivot confirms that the time
since the grant, plus the finalize and restart deadlines, still fits in
`updateTimeout` less 10 minutes. If not, it ends the grant and counts an
attempt. With settings that fit, that happens only if centerpivot itself
stopped for a while, or a stage started over after the channel moved.

`recoveryDeadline` and `settleTime` come after the agent's report, and
`checkInterval` before the grant, so none of them is part of the budget.

## Labels, taints, annotations, and finalizers

The table shows the defaults. Only the three [Trident annotations](#using-another-trident-annotation-prefix)
can use a different prefix.

| Key | On | Written by | Meaning |
|---|---|---|---|
| `centerpivot.unbounded-cloud.io/policy` | Machine label | An administrator or provisioner | Enrolls the Machine in a named policy. |
| `centerpivot.unbounded-cloud.io/managed` | Node label | Worker owner | `"true"` enables Trident configuration by the Unbounded host agent and selects node-info by default. |
| `centerpivot.unbounded-cloud.io/app` | Node label | A MachineConfiguration's `nodeLabels` | The name of the policy app the node runs. Needed when the policy has more than one. |
| `centerpivot.unbounded-cloud.io/track` | Node label | A MachineConfiguration's `nodeLabels` | The node's Nebraska track, instead of its app's `defaultTrack`. |
| `centerpivot.unbounded-cloud.io/canary` | Node label | A MachineConfiguration's `nodeLabels` | `"true"`: the node goes first among due nodes. |
| `centerpivot.unbounded-cloud.io/paused` | Node label | An administrator | `"true"`: start no new update on this node. An update under way finishes. |
| `centerpivot.unbounded-cloud.io/updating` | Node taint, `NoSchedule` | centerpivot | The node is being drained or restarted. |
| `centerpivot.unbounded-cloud.io/update-request` | Node annotation | centerpivot | The request for the node's agent. |
| `centerpivot.unbounded-cloud.io/update-status` | Node annotation | `trident-acl-agent` | The result of the request. |
| `centerpivot.unbounded-cloud.io/update-commit-status` | Node annotation | `trident-acl-agent` | After the restart, whether the node is running the new copy. |
| `centerpivot.unbounded-cloud.io/agent-info` | Node annotation | `centerpivot-node-info` | The node's [Nebraska identity](#node-identity). |
| `karpenter.sh/do-not-disrupt` | Node annotation | centerpivot, while the node uses a slot or is held | Keeps Karpenter from choosing to disrupt the node. |
| `centerpivot.unbounded-cloud.io/do-not-disrupt` | Node annotation | centerpivot | Marks a `karpenter.sh/do-not-disrupt` centerpivot set, so it removes only its own, when the node gives its slot back and isn't held. |
| `cluster-autoscaler.kubernetes.io/scale-down-disabled` | Node annotation | centerpivot, while the node uses a slot or is held | Keeps the Cluster Autoscaler from scaling the node down. |
| `centerpivot.unbounded-cloud.io/scale-down-disabled` | Node annotation | centerpivot | Marks a `cluster-autoscaler.kubernetes.io/scale-down-disabled` centerpivot set, so it removes only its own, when the node gives its slot back and isn't held. |
| `centerpivot.unbounded-cloud.io/state` | Machine annotation | centerpivot | The node's state. |
| `centerpivot.unbounded-cloud.io/grant` | Machine finalizer | centerpivot | Keeps the Machine for Nebraska grant cleanup and outstanding requests during deletion or a prefix change. |

centerpivot reads the managed, app, track, canary, and paused labels from the
Node. Set all but paused through a MachineConfiguration's `nodeLabels`, so they
survive a rebuild. The host agent reads the managed label from the labels kubelet
registers with, so labeling the Node directly isn't enough to make a node
managed.

### The state annotation

An example, for a node that's restarting into a new version:

```json
{
  "phase": "Restarting",
  "policy": "edge",
  "since": "2026-11-18T10:31:00Z",
  "lastCheck": "2026-11-18T10:02:00Z",
  "nodeUid": "6f1c0a52-8d3e-4b7a-9c61-2f4e8a9b1d07",
  "targetVersion": "3.20261129.1",
  "attempts": 1,
  "grant": {
    "server": "https://nebraska.example.com/v1/update",
    "appId": "11111111-2222-3333-4444-555555555555",
    "track": "stable",
    "machineId": "ebb9a2bb-9365-d34e-133f-8da0664e7366",
    "version": "3.20261128.1",
    "arch": "amd64",
    "at": "2026-11-18T10:02:00Z"
  },
  "request": {
    "schemaVersion": "1.0",
    "nodeUpdateId": "550e8400-e29b-41d4-a716-446655440000",
    "operationId": "c9d6f0a2-3b41-4e8d-9f27-1a5b6c7d8e90",
    "operation": "finalize",
    "targetVersion": "3.20261129.1",
    "server": "https://nebraska.example.com/v1/update",
    "appId": "11111111-2222-3333-4444-555555555555",
    "track": "stable"
  },
  "requestedAt": "2026-11-18T10:29:00Z",
  "workloads": [
    {"kind": "Deployment", "namespace": "shop", "name": "web", "available": 3}
  ]
}
```

| Field | Meaning |
|---|---|
| `phase` | The node's [phase](#phases). |
| `policy` | The policy whose slot the node took. The update counts against it, and is taken care of, while the Node is gone. |
| `since` | When the node entered its phase. |
| `lastCheck` | When the node was last checked for an update. |
| `nodeUid` | The Node whose check was recorded. Only this Node can receive the update's requests. |
| `targetVersion` | The version granted, or last tried. |
| `attempts` | Failed [attempts](#attempts) at `targetVersion`. |
| `grant` | The update check that took the grant: the server, app, track, instance ID, version, and architecture, and when. Nebraska's update timeout counts from then. |
| `confirm` | The [check after the restart](#the-check-after-the-restart), in the same form, until it's answered. |
| `endGrant` | A grant centerpivot still has to end, in the same form. |
| `endingSince` | When centerpivot began trying to end `endGrant`. |
| `request` | The request the node's agent is carrying out. |
| `requestKey` | The Node annotation used for this update. Earlier states without a key used the default prefix. |
| `previousRequest` | Fingerprint of the original Node UID, request key and value to recognize an unfinished replacement or cleanup after a restart. |
| `requestedAt` | When `request` was written. The agent's deadlines count from then. |
| `timing` | Deadline inputs captured for the update, so a policy edit cannot extend it. |
| `acknowledged` | The agent has already answered this operation. Losing that response does not shorten the remaining operation deadline. |
| `workloadReadFailed` | The controller saw stage success but couldn't establish the workload baseline. |
| `verificationUntil` | End of a single observation window for independent health evidence following a late commit. |
| `compatibilityRetries`, `retryAt` | Consecutive incompatible stage outcomes and earliest time to try again. |
| `keepSlot` | Keep charging the availability budget even if the held Node can serve workloads. |
| `workloads` | The workloads whose pods the drain moved, with how many of each's pods were available before. |
| `recoveredAt` | When the moved workloads recovered. The settle time counts from then. |
| `keepTaint` | A held node keeps its taint. |
| `heldApp` | The app ID an app hold stops. |
| `lateReport` | The node as Nebraska would know it at the new version, in the same form as `grant`, while it's held after its `finalize` was requested, in case it [restarts into that version later](#a-late-restart). |
| `reason` | Why the node is held, or what its last step found. |

### Update requests and statuses

The request follows
[`trident-acl-agent`'s annotation contract](https://github.com/microsoft/trident/blob/main/docs/Explanation/Trident-ACL-Agent.md#the-annotation-contract),
written as compact JSON with exactly the contract's fields:

| Field | Meaning |
|---|---|
| `schemaVersion` | `"1.0"` |
| `nodeUpdateId` | The same for one update's `stage`, `finalize`, and commit. |
| `operationId` | New for each request. |
| `operation` | `stage` or `finalize`. |
| `targetVersion` | The version granted. |
| `server`, `appId`, `track` | Where to get it: the grant's Nebraska URL, app ID, and track. |

The agent's statuses carry the same `nodeUpdateId` and `operationId`. A status
left over from an earlier request doesn't answer a new one. A commit must
use the finalize IDs and report `commit` on the commit key. The ordinary
status must name the requested operation. Status schemas `1.x` with a numeric
minor version are compatible; requests still use `1.0`. Recognized codes are
`InProgress`, `Success`, `AlreadyAtTarget`, `NotStaged`, `OperationFailed`,
`TargetBootFailed`, `AgentInternalError`, and `InvalidRequest`; all but
`InProgress` are final.

An unreadable or mismatched result never authorizes a drain or proves a
reboot succeeded. Centerpivot reports invalid responses and waits for the
agent to correct them within the applicable deadline. `statusDeadline` applies
when no valid response has been observed. A first valid response seen after
failover still counts within the original operation window. `AlreadyAtTarget` needs independent
confirmation: `agent-info` must identify the original host and exact target,
including build metadata. After a drain, the Node must also be Ready.

### Newer agents and controller outages

An unfamiliar nonempty result or unsupported major schema with matching IDs
does not establish that an image failed. If the stage deadline expires with
that response, centerpivot retracts its request and ends the grant. It goes
Idle without counting an installation failure. The retry delay starts at 15
minutes and doubles to four hours, with a floor of `checkInterval`. A stable
per-Machine spread of up to 25% keeps retries from landing together. Nebraska
still records an ended grant as a failed update.

An uncertain finalize keeps the Node drained. A valid commit can still
confirm a reboot even if the earlier finalize result was unfamiliar. At the
restart deadline, an unfamiliar commit code on a supported schema can let the
same host serve again if it is Ready and reports the exact target. The Node
remains held and uses a slot: a running image does not prove the boot order
was committed. An incompatible major schema cannot release the taint. Check
the agent and boot state before clearing a hold.

Deadlines limit new disruptions. At or after the cutoff a late stage success
cannot start a drain, an expired drain cannot authorize a reboot, and a
controller restart does not reset those clocks. A valid commit for the
recorded finalize can still establish that an update already finished. If the
controller finds a successful or incompatible commit response at the restart
deadline but readiness or version evidence is lagging, it allows one observation window of at most two
minutes, capped by `statusDeadline`. No new disruption is authorized in this
window. A persistent health failure still stops the app. The reboot budget
starts when the controller sees finalize success or a commit response, no later
than the original finalize deadline. Recovery timing starts when the update is verified. After a hold is
recorded, late evidence can help end a grant but cannot clear the hold.

centerpivot writes a request only to the Node its update started on, and
removes it when the node goes back to Idle or is held. The default request
key is reserved for centerpivot. On a custom key even an enrolled Node can
have a request from an earlier writer. An unrecognized request is never
replaced or removed. The Node counts as unavailable while it carries the
request. If an update is in progress, centerpivot holds the Node and keeps
any drain protection. Check the host and the previous writer before cleaning
up the request. Removing it does not automatically clear a recorded hold.
Clearing Machine state first can leave a request centerpivot no longer owns.

### Using another Trident annotation prefix

If the hosts already watch a different prefix, set `CENTERPIVOT_IMAGE` to the
controller image and render the controller and Node admission policy together:

```sh
go run ./cmd/centerpivot/internal/render --policies policies.yaml \
  --output-dir bin/centerpivot-direct --trident-prefix updates.example.com \
  --image "$CENTERPIVOT_IMAGE"
```

This sets `tridentAnnotationPrefix: "updates.example.com"` in the controller's
configuration. The prefix must be a DNS subdomain. The controller reads it at
startup and uses it for every policy. It writes `updates.example.com/update-request`
and reads `updates.example.com/update-status` and `updates.example.com/update-commit-status`.
It never writes requests or accepts results under other prefixes.
The `managed` label, `agent-info`, Machine state and scheduling protections keep
their usual keys.

The operator and Unbounded host agent default to `centerpivot.unbounded-cloud.io`.
An independent installation must coordinate the prefix across the controller,
Node admission and host configuration. Keep source restrictions in sync with
the validated rollout settings and any outstanding updates.

The controller does not configure the hosts. Check the effective
`TRIDENT_ACL_AGENT_KUBERNETES_ANNOTATION_PREFIX` on every managed host, including
any systemd drop-ins applied at worker startup. With Unbounded's host agent,
the host's prefix override must sort after `zz-unbounded-centerpivot.conf`,
for example `zzz-external.conf`. If a request appears on the
Node but the agent never answers, compare the prefix it watches with the actual
request key. Also check the [host prerequisites](#requirements), especially the
kubelet identity, `IMAGE_VERSION` and the agent's timeouts.

Use one writer per Node. To change prefixes, first pause new updates with
`maxUnavailable: 0` on every policy. Keep the old controller running until
all hosts are accounted for, all updates and grant cleanup have finished, and
all holds are resolved. Check that no Node carries an outstanding request under
either prefix. Stop the old controller before switching the hosts, configuration
and admission policy together. Verify the effective settings before restoring
the budgets. If centerpivot reports an unfinished request under another key,
restore the previous prefix and let it finish. It will not replay the recorded
request under a new key.

Other host agents using `aclupdate.Reconcile` can select a dedicated absolute
`ConfigDir` and a systemd `DropInName` ending in `.conf`. Use the same settings
for disable and `Config.Remove` on reset. Leave them empty to use the defaults.
Choose trusted, stable locations before enrollment; changing them later requires
removing the old configuration first. The host owner decides when to enable
Trident independently of which controller writes requests.

For version-specific tracks that include `+` build metadata, set the app's
`defaultTrack`. The `+` character is not valid in Kubernetes label values.

## Status, metrics, and Events

### The CenterPivotReady condition

The operator publishes the same `CenterPivotReady` condition on all Sites.
It reports holds and grants across all Machines, regardless of Site labels.

| Status | Reason | Meaning |
|---|---|---|
| `True` | `Disabled` | No Site requests an operator-managed installation and cleanup is complete. |
| `False` | `ShuttingDown` | New checks have stopped. The message identifies cleanup blockers or the current removal step. |
| `False` | `InvalidPolicies` | The administrator's ConfigMap is missing or invalid. |
| `False` | `InstallationConflict` | A separate installer owns the configuration. |
| `True` | `Reconciled` | centerpivot is installed, and no hold stops an app. The message names a node held on its own, if there is one, with how many are held, and how to clear the hold. |
| `False` | `UpdatesHeld` | A hold stops an app. The message names the app ID, the Machine, how many nodes are held, the reason, and what to do. |
| `False` | `GrantsNotEnded` | centerpivot hasn't been able to end a node's grant for 10 minutes. The message names the Machine, the Nebraska's host, since when, and how many grants. `UpdatesHeld` takes precedence. |

The condition can also carry the reasons every operator component shares, such
as `OverrideNotApplied` when a [workload override](https://unbounded-cloud.io/reference/workload-overrides/)
can't be applied.

`kubectl get sites -o wide` shows whether each Site enables centerpivot, in its
`Center Pivot` column.

### Metrics

Both replicas serve Prometheus metrics on port 8080, at `/metrics`. Only the
active replica hands out slots and runs updates, so read these from it: the
other reports none of them but a `centerpivot_held_nodes` of 0.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `centerpivot_nodes` | Gauge | `policy`, `app`, `version` | Managed nodes with an `agent-info`, by policy, app name, and the version their `agent-info` shows. `app` is empty for a node whose app can't be told. |
| `centerpivot_updating_nodes` | Gauge | `policy`, `phase` | Nodes with an update under way, by policy and phase. |
| `centerpivot_held_nodes` | Gauge | | All held nodes. |
| `centerpivot_compatibility_backoff_nodes` | Gauge | `policy` | Machines waiting to retry after an unfamiliar stage result or incompatible schema. |
| `centerpivot_updates_blocked` | Gauge | `policy`, `reason` | `1` while a policy's due nodes can't start, by reason: `held`, `unavailable`, `ending_grants`, `missing_identity`, `invalid_state`, `rate_limit`, `probing` or `invalid_settings`. See [Who gets a free slot](#who-gets-a-free-slot). |
| `centerpivot_phase_seconds` | Histogram | `policy`, `app`, `phase`, `next` | How long nodes spent in each phase of an update, by the phase they left and the one they went to, so a drain that missed its deadline stands apart from one that finished. Buckets from 5 seconds to about 43 minutes. |

### Events

centerpivot records Events on the Node, or on the Machine while the Node
doesn't exist, from the `centerpivot` controller. A Node's Events are in the
`default` namespace.

| Reason | Type | When |
|---|---|---|
| `UpdateGranted` | Normal | Nebraska granted a version, and centerpivot asked the agent to stage it. |
| `Updated` | Normal | The node runs the new version, or already ran it at the finalize. |
| `NextGrantEnded` | Normal | The check after the restart found that the agent's report took a grant of the next version, or got an answer that may hold one without offering it, and centerpivot ended it. |
| `UpdateReported` | Normal | Nebraska still had the update in progress, so centerpivot reported it finished. |
| `UpdateEnded` | Normal | centerpivot reported a stopped update to Nebraska as failed, ending its grant. |
| `LateUpdateEnded` | Normal | A node held after its `finalize` was requested restarted into the new version anyway, so centerpivot ends any grant the agent's report took. The node stays held. |
| `DrainBlocked` | Warning | The drain check failed, so the node wasn't checked. The message says which pod, and why. |
| `DrainDeadline` | Warning | The drain missed its deadline. |
| `WorkloadsNotRecovered` | Warning | After an update that stopped, the moved workloads didn't recover in time or centerpivot couldn't verify recovery. The message says whether the node gave its slot back, or keeps it while it keeps its taint. |
| `NebraskaUnreachable` | Warning | The update check didn't reach Nebraska. |
| `NebraskaCAUnusable` | Warning | The policy's CA ConfigMap, or its `ca.crt`, is missing or holds no certificate. |
| `GrantNotEnded` | Warning | A grant couldn't be ended within the policy's `updateTimeout`, so centerpivot let it go. Nebraska counts it as timed out at its own update timeout. |

Each phase change is also logged by the active replica, with the target
version and the reason.

## Permissions and admission policies

Creating a Machine with a policy label or updating that label enrolls a
worker. Grant those permissions to identities you trust to select a rollout
policy. The Unbounded host daemon normally copies only the networking Site
label into Machine metadata during registration. Its permission to create a
Machine also permits specifying a policy label at creation. Updating status
alone does not grant permission to relabel an existing Machine.

centerpivot's two service accounts have only the permissions they need, and
ValidatingAdmissionPolicies narrow what they may write further than RBAC can.

**`centerpivot`** may:

1. read and patch Nodes and Machines;
2. read MachineOperations when coordination is enabled;
3. list Pods and evict them, including dry-run evictions, and read the
   DaemonSets, ReplicaSets, Deployments, and StatefulSets that own them;
4. create Events;
5. read ConfigMaps for policies, controls and CAs, and use a Lease for leader election, in
   its own namespace.

**`centerpivot-node-info`** may read and patch Nodes.

The admission policies:

| Policy | Applies to | Allows |
|---|---|---|
| `centerpivot-node-restriction` | `centerpivot`'s updates of Nodes | Only its own taint, as `NoSchedule` with no value; the `update-request` annotation; and `karpenter.sh/do-not-disrupt` and `cluster-autoscaler.kubernetes.io/scale-down-disabled`, each only together with its own marker: set to `"true"`, with the marker `"true"`, where it isn't set, even if the marker is left from before; or removed, with the marker, where its marker is. One something else set stays. A request must name the Nebraska URL and one of the app IDs of an allowed rollout source. |
| `centerpivot-machine-restriction` | `centerpivot`'s updates of Machines | Only the state annotation, and its own finalizer. |
| `centerpivot-machine-state-protection` | Everyone else's creates and updates of Machines | No one but centerpivot may set or change a Machine's state annotation. Anyone may remove it, which clears a hold. So credentials that can create Machines, as the host agent's can, can't forge a state. |
| `centerpivot-node-info-restriction` | `centerpivot-node-info`'s updates of Nodes | Only the `agent-info` annotation, and only on the Node its pod's token is bound to, by name and UID. |

`trident-acl-agent` writes its statuses with kubelet's own client certificate,
which can change only its own Node. It accepts only an `https` Nebraska URL, and
checks each image against a checksum from Nebraska.

If your Nebraska requires its Omaha secret in the update URL, anyone who can
read the policy ConfigMap, or a managed Node's annotations, can read the secret.
`CenterPivotReady` names only the URL's host.

## Interaction with the rest of Unbounded

### Karpenter and the Cluster Autoscaler

A drained node is empty, which Karpenter's consolidation and the Kubernetes
Cluster Autoscaler's scale-down both look for, and an autoscaler that removes a
held node can delete its Machine, and the hold with it, so the next node would
update without anyone looking.
So while a node uses a slot, including while the workloads a stopped update
moved recover, and while it's held, until a person clears the hold, centerpivot
sets two annotations on the Node, each with a marker of its own:

| Annotation | centerpivot's marker | Keeps |
|---|---|---|
| `karpenter.sh/do-not-disrupt: "true"` | `centerpivot.unbounded-cloud.io/do-not-disrupt` | Karpenter from choosing to disrupt the node |
| `cluster-autoscaler.kubernetes.io/scale-down-disabled: "true"` | `centerpivot.unbounded-cloud.io/scale-down-disabled` | The Cluster Autoscaler from scaling the node down |

It sets both, whichever autoscaler the cluster runs: each reads only its own.
It removes each, with its marker, once the node gives its slot back and isn't
held. If something else removes one while centerpivot's marker for it is still
there, centerpivot sets it again. If something else set one in the first place,
centerpivot leaves that one alone, and never removes it. Each autoscaler honors
only `"true"`, so one something else set to another value, such as `"false"`,
leaves the node to that autoscaler.

### Rebuilds

Deleting a Node rebuilds the node's nspawn machine. The Machine's state
survives, and `trident-acl-agent` waits for the new Node.

1. While the Node is gone, the Machine uses a slot.
2. In Checking, if the Node is gone, its UID or `machineId` changed, or an
   older controller recorded a check without a UID, centerpivot goes back to
   Idle and ends any grant the check may have taken. The next check starts fresh.
3. A Node rebuilt in Staging or Draining ends the update: the node goes back to
   Idle, its grant is ended, and it starts over at a later check. No attempt is
   counted. centerpivot never writes the old update's request to the new Node,
   which wasn't drained.
4. In Finalizing, the host may already be restarting. The new Node gets the
   taint, but no `finalize` request. centerpivot waits for a final commit status
   until the combined finalize and restart deadlines after the request. Without
   one it holds the node, keeping its taint and slot until the hold is cleared.
   A matching commit `InProgress` means the host rebooted, so it also stops the
   app at that deadline. `InProgress` doesn't extend the wait.
5. If the Node stays missing past `restartDeadline` in Staging, Draining or
   Finalizing, centerpivot holds the node on its own. In Restarting it also
   stops the app. In both Finalizing and Restarting the hold keeps the slot,
   and the Node gets the taint when it returns.

Set the labels centerpivot reads through the MachineConfiguration's
`nodeLabels`, so they survive the rebuild.

### MachineOperations and cordons

Unbounded has no shared way yet for components that restart or replace nodes to
claim one. Until it does, a node whose Machine has an unfinished
MachineOperation, or whose Node is cordoned, is unavailable: centerpivot starts
no update on it, and counts it against `maxUnavailable`. It doesn't stop an
update already under way. A held operation, waiting for its turn in a selector
rollout, doesn't count.

### Deleted Machines

The grant an update holds, or has left to end, is recorded in the Machine's
state, so the `centerpivot.unbounded-cloud.io/grant` finalizer keeps the Machine
while the state records one. Deleting a Machine ends its update at once,
and the finalizer goes when the grant is ended, or once the grant
is older than the policy's `updateTimeout`. If a prefix change or failed Node
patch leaves the Machine's request on its Node during deletion, the finalizer
stays until the request or Node is gone. Restore the original prefix to let
centerpivot retract the request. If another Machine names the same Node,
correct the duplicate so that cleanup can continue.


### Leader changes

All of centerpivot's state is on Nodes and Machines, written with each object's
`resourceVersion`, so a new leader continues where the old one stopped, and two
overlapping leaders can't both write a request. A request recorded by a pass
whose Node write failed is written later only if it's still within its
deadlines. Before retrying a `stage` write, centerpivot verifies the host
identity and checks that the target is still an upgrade. A matching request
or status, including `InProgress`, means the stage was already issued, so
centerpivot follows its status instead. An earlier leader may already have sent
a recorded check. The new leader ends any grant the earlier send may have
taken unless Nebraska's answer shows none is open (see
[Checking's outcomes](#checkings-outcomes)).

### Turning centerpivot off

The Site switch controls installation only. If any Site requests centerpivot,
all enrolled Machines participate independently of their infrastructure Site.
Turning off the last switch stops new work. Keep the administrator's
ConfigMap and CA references available. After allowing in-flight checks to
settle, the operator checks Machine and Node cleanup against the API server.
Active updates, grants, finalizers, unreadable state, uncertain reboots,
retained slots, application holds, displaced workloads, updating taints,
owned requests and autoscaler protections prevent removal. A settled local
diagnostic can remain on its Machine after its owned protections are gone.

The operator removes the workloads and access bindings first, waits for
their pods to exit, then removes the remaining workload permissions and
admission policies. It deletes its installation ConfigMap last. The
administrator's configuration, Machine history, state-protection admission
policy and its binding stay for re-enablement. Enabling any Site restores
the installation. With no Site left for status, check the operator log.
An orphaned Node can retain a request or a protection. Restore its matching
Machine for cleanup, or verify the host's update and reboot outcome before
manually resolving the leftover. A terminating pod on an unreachable Node
also blocks removal: restore connectivity or confirm the host has stopped
before completing pod deletion. Shutdown has no forced-removal timeout.

For independent installations, set `enabled` to `false` in the installer's
`control.json`, retaining the source list. Leave the controller running.
When the only remaining blockers are autoscaler markers on settled local
holds, set `releaseDiagnostics: true` in the disabled control and wait for
the markers to disappear. Remove the resources in the order above, not
by deleting the whole manifest directory. Permanent retirement of saved
state is separate from reversible disablement.

## Requirements

### ACL images

1. **`IMAGE_VERSION`** in the image's os-release must be strict semver, differ
   for every released build, only increase, and stay in every image. The agent
   reports it to Nebraska as the node's version, and centerpivot compares it
   with the granted version after the restart. If two builds shared one, an
   update between them would look like a failed one. A node whose image doesn't
   set it has no version, and isn't updated.
2. **The Nebraska package's version must equal the image's `IMAGE_VERSION`.**
   Otherwise, after the restart, `agent-info` never shows the granted version,
   and the node is held at `restartDeadline`, which stops its app.
3. **Build metadata** after a `+` doesn't count in semver comparisons, so the
   part that changes with each build must be in the main version or the
   prerelease.

### Trident and trident-acl-agent

1. `trident-acl-agent` must be installed on the host, with the annotation
   contract. Without it, its node is held at its first `statusDeadline`.
2. Trident 0.31.0 or later detects a failed first boot: the agent reports the
   commit failed, and centerpivot holds the node, and its app, at once. Earlier
   versions reported the commit a success after falling back; centerpivot then
   holds the node at `restartDeadline`, since `agent-info` still shows the old
   version.

### The host agent

On a managed ACL node, Unbounded's host agent configures `trident-acl-agent`
each time the node's nspawn machine starts:

1. It writes a kubeconfig, `/etc/unbounded/trident-acl-agent/kubeconfig`, that
   names the API server, its CA, and kubelet's client certificate. It binds the
   active machine's kubelet certificate directory read-only where the agent
   reads it, so the agent follows the certificate as kubelet rotates it.
2. It writes a systemd drop-in,
   `/etc/systemd/system/trident-acl-agent.service.d/zz-unbounded-centerpivot.conf`,
   which sets annotation mode, the `centerpivot.unbounded-cloud.io` prefix, that
   kubeconfig, the Node's name from kubelet's certificate, `IMAGE_VERSION` as
   the version key, and a failure rather than `0.0.0` when the version can't be
   read. It sets the agent's stage and finalize timeouts to 20 and 10 minutes,
   which centerpivot's deadlines build on, and turns on the agent's Nebraska
   affinity cookie, so where a load balancer in front of Nebraska offers one,
   the agent's later requests reach the server its check reached. Its name
   sorts after ACL's own drop-ins, so its settings win.
3. It enables the agent, and restarts it when either file changed.
4. It undoes this, at the node's next start, once the managed label is gone,
   and when the node is reset. It turns the agent off only if it turned it on.

This needs:

1. **nspawn isolation.** The host agent does this, and binds the host's machine
   ID into the node's machine, only for the
   [nspawn](https://unbounded-cloud.io/reference/agent/nspawn/) isolation mode. Don't label
   nodes in [container](https://unbounded-cloud.io/reference/agent/isolation-container/) or
   `none` isolation managed.
2. **A bootstrap token.** kubelet must join with a bootstrap token, which leaves
   it a client certificate the agent can use. With a direct kubeconfig or an
   exec credential, the host agent logs that it can't configure the agent, and
   centerpivot holds the node when the agent doesn't answer.
3. **The managed label at registration.** The host agent reads the managed
   label from the labels kubelet registers with, so set it through the Machine's
   MachineConfiguration, or when the machine joins.

### Nebraska

1. **One database behind the update URL.** centerpivot's check takes the grant,
   and the agent's own check during the stage has to find it. If the URL spread
   checks across Nebraska instances with separate databases, the agent could
   miss the grant, and the node would count twice against the group's limits.
2. **Each group's update timeout at least the policy's `updateTimeout`.**
   Otherwise Nebraska counts updates as timed out, and in safe mode enough
   timeouts turn the group's updates off, in every cluster. A group with a
   60-minute timeout doesn't fit the default deadlines.
3. **Safe mode,** if you use it, doesn't gate the first update of a version as
   you might expect, since every grant centerpivot ends counts as an attempt
   (see [What Nebraska records](#what-nebraska-records)). centerpivot's own
   canaries and app holds stop a bad version within a cluster.
4. **`DisableUpdatesOnFailedRollout` off.** With it on, one blocked drain could
   stop a group in every cluster.
5. **Checksums the agent can use.** The agent checks each image against a
   checksum from Nebraska, which it reads from the package's labels by default.
   Nebraska must serve package labels.

### Kubernetes

The admission policies need ValidatingAdmissionPolicy, and
`centerpivot-node-info-restriction` needs the node's name and UID in a pod's
service account token, which Kubernetes 1.30 and later provide.

## See also

- [Update Azure Container Linux Nodes with centerpivot](https://unbounded-cloud.io/guides/centerpivot/)
- [Workload Overrides](https://unbounded-cloud.io/reference/workload-overrides/), for the
  `centerpivot` Deployment and `centerpivot-node-info` DaemonSet
- [nspawn isolation](https://unbounded-cloud.io/reference/agent/nspawn/)
- [Node Operations](https://unbounded-cloud.io/guides/operations/node-operations/)
- [Trident's annotation contract](https://github.com/microsoft/trident/blob/main/docs/Explanation/Trident-ACL-Agent.md#the-annotation-contract)
- [Nebraska](https://github.com/flatcar/nebraska)
