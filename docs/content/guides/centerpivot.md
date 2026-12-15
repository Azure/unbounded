---
title: "Update Azure Container Linux Nodes with centerpivot"
weight: 13
description: "Roll Azure Container Linux OS updates from Nebraska across a Site's nodes, a few nodes at a time."
---

centerpivot updates a Site's Azure Container Linux (ACL) nodes from Nebraska,
the update server ACL uses. You publish a version in Nebraska; centerpivot takes
the Site's nodes to it a few at a time. For each node it asks Nebraska whether
the node has an update, moves the node's workloads elsewhere, has the node's
`trident-acl-agent` install the version with an A/B update, and checks that the
node came back healthy on it. When an update goes wrong, it stops and holds the
node until you look.

This guide sets centerpivot up, shows how to watch a rollout and recover from a
failure, and runs a demo on local VMs. The
[centerpivot reference](https://unbounded-cloud.io/reference/centerpivot/) explains each
step in depth.

## Prerequisites

- An Unbounded cluster with the operator installed, at least one Site, and
  Kubernetes 1.30 or later.
- ACL nodes joined through Unbounded's host agent, with their node stack in an
  [nspawn machine](https://unbounded-cloud.io/reference/agent/nspawn/), the default.
  centerpivot doesn't update nodes in `container` or `none` isolation.
- kubelet on those nodes joined with a bootstrap token, which leaves it the
  client certificate `trident-acl-agent` uses.
- `trident-acl-agent` installed on the ACL hosts, as ACL ships it.
- ACL images whose os-release sets `IMAGE_VERSION` to a strict semver version,
  such as `3.20261128.1`, that differs for every build and only increases.
- A Nebraska server that the cluster's pods and the ACL hosts can reach over
  HTTPS, with one database behind its update URL, and support for package
  labels.
- `kubectl` and `jq`, for the examples below.

## 1. Prepare Nebraska

centerpivot asks Nebraska, as each node, for the version the node should run.
Set Nebraska up like this:

| Nebraska | What to set |
|---|---|
| Application | One per image flavor, such as ACL with NVIDIA drivers and ACL with AMD drivers. Its ID goes in the Site's `apps[].appID`. |
| Package | One per build. Its version must be exactly the build's `IMAGE_VERSION`, since that's what nodes report after they update. Its URL and file name point at the build's COSI file. `trident-acl-agent` checks each image against a checksum from the package's labels: the end-to-end harness publishes the SHA-384 of the COSI's `metadata.json`, in hex, as the label `cosi.metadata.sha384`. |
| Channel | Points at the package the nodes should run. Publish packages and channels for the nodes' architecture: centerpivot reports `arm64` nodes as `aarch64`, as the agent does. |
| Group | One per track. Its track is the name nodes check with: the app's `defaultTrack` in the Site, or a node's `centerpivot.unbounded-cloud.io/track` label. |

Publish a higher semver version for each update. Changing only build metadata
after `+` doesn't count. Even if Nebraska grants an equal, older, or malformed
version, centerpivot ends the grant without staging it.

Then set each group's rollout policy:

1. **Update timeout: at least the Site's `updateTimeout`,** which is 2 hours by
   default. centerpivot ends every update's grant at least 10 minutes before
   the Site's `updateTimeout`; if the group's timeout were shorter, Nebraska
   would count updates as timed out. A 60-minute group timeout doesn't fit
   centerpivot's default deadlines (see [Shorter update timeouts](#shorter-update-timeouts)).
2. **Rollout limits and office hours** work as usual, across every cluster that
   uses the group. When Nebraska refuses a node's check for a limit,
   centerpivot gives the slot back, and checks that node again after
   `checkInterval`.
3. **Safe mode: leave it off, or don't rely on it.** In safe mode, Nebraska
   allows one update at a time until one node has finished or failed an update
   to the group's version, and turns the group's updates off when timed-out
   updates reach its limit. centerpivot reports every update it stops as failed,
   including a drain a PodDisruptionBudget held up, and Nebraska counts that as
   the version's first attempt, which lifts the one-at-a-time limit before any
   node has booted the version. Use centerpivot's [canaries](#canaries) and
   holds to stop a bad version instead.

If you run a Nebraska build with its `DisableUpdatesOnFailedRollout` server
option, turn the option off: with it on, one blocked drain could turn a group's
updates off in every cluster. Upstream Nebraska leaves it off.

## 2. Mark nodes managed

centerpivot updates only nodes labeled
`centerpivot.unbounded-cloud.io/managed=true`, and the host agent configures
`trident-acl-agent` only when kubelet registers the node with that label. So set
it in the `nodeLabels` of the nodes' MachineConfiguration, where it also
survives a rebuild, rather than with `kubectl label`:

```yaml
apiVersion: unbounded-cloud.io/v1alpha3
kind: MachineConfiguration
metadata:
  name: acl-edge
spec:
  template:
    kubernetes:
      nodeLabels:
        unbounded-cloud.io/site: edge
        centerpivot.unbounded-cloud.io/managed: "true"
```

{{< callout type="important" >}}
A configuration's `nodeLabels` replace the labels the Machine itself names, so
list every label the nodes need, not just centerpivot's.
{{< /callout >}}

Assign the configuration to each Machine, then
[recreate the node](https://unbounded-cloud.io/guides/operations/node-operations/#node-recreation)
so kubelet registers it with the new labels:

```bash
kubectl apply -f acl-edge.yaml
kubectl unbounded machine config assign acl-1 --config acl-edge

kubectl cordon acl-1
kubectl drain acl-1 --ignore-daemonsets --delete-emptydir-data
kubectl delete node acl-1
kubectl get machines acl-1 -w
```

Do this before you enable centerpivot, or one node at a time: a node being
rebuilt counts against the Site's `maxUnavailable`.

A machine that joins later can join with the label, for example with
`kubectl unbounded machine manual-bootstrap ... --node-label centerpivot.unbounded-cloud.io/managed=true`,
and be assigned the configuration afterward.

Check the labels:

```bash
kubectl get nodes -l centerpivot.unbounded-cloud.io/managed=true
```

On a managed host, the host agent has written a drop-in for
`trident-acl-agent`, and started it:

```bash
systemctl status trident-acl-agent
systemctl cat trident-acl-agent | grep -A20 zz-unbounded-centerpivot.conf
```

## 3. Enable centerpivot on a Site

A minimal setup, with one image flavor and the defaults:

```yaml
# centerpivot.yaml
spec:
  components:
    centerPivot:
      enabled: true
      nebraskaURL: https://nebraska.example.com/v1/update
      apps:
        - name: acl
          appID: 11111111-2222-3333-4444-555555555555
          defaultTrack: stable
```

```bash
kubectl patch site edge --type merge --patch-file centerpivot.yaml
```

With the defaults, centerpivot updates one node of the Site at a time, checks
each node once an hour, and ends each update's Nebraska grant within 2 hours,
so the Nebraska groups' update timeout must be at least that.

A complete example, with two image flavors, a private CA, and every other
setting at its default:

```yaml
spec:
  components:
    centerPivot:
      enabled: true
      # Nebraska's update endpoint. Must be https.
      nebraskaURL: https://nebraska.example.com/v1/update
      # One app per image flavor. A node runs the app its
      # centerpivot.unbounded-cloud.io/app label names, or the only app.
      apps:
        - name: acl-nvidia
          appID: 11111111-2222-3333-4444-555555555555
          defaultTrack: stable
        - name: acl-amd
          appID: 66666666-7777-8888-9999-000000000000
          defaultTrack: stable
      # A ConfigMap in unbounded-system whose ca.crt signs Nebraska's
      # certificate. Omit it to use the image's certificates.
      caConfigMap: nebraska-ca
      # How many of the Site's managed nodes may be updating or otherwise
      # unavailable at once: a number, or a percentage in quotes.
      maxUnavailable: 1
      checkInterval: 1h
      # No longer than the Nebraska groups' update timeout.
      updateTimeout: 2h
      statusDeadline: 5m
      drainDeadline: 30m
      restartDeadline: 30m
      recoveryDeadline: 30m
      settleTime: 5m
      # Like kubectl drain --delete-emptydir-data and --force.
      deleteEmptyDirData: false
      movePodsWithNoController: false
```

The reference's [Settings](https://unbounded-cloud.io/reference/centerpivot/#settings)
explains each one.

The API server refuses a Site whose deadlines don't fit in `updateTimeout`:
`updateTimeout` must be at least 40 minutes, plus twice `statusDeadline`, plus
`drainDeadline` and `restartDeadline`.

Check that centerpivot is running, and that each managed node has published
its identity:

```bash
kubectl -n unbounded-system get deployment centerpivot
kubectl -n unbounded-system get daemonset centerpivot-node-info
kubectl get site edge -o jsonpath='{.status.conditions[?(@.type=="CenterPivotReady")]}' | jq .

kubectl get nodes -l centerpivot.unbounded-cloud.io/managed=true -o json | jq -r '
  .items[]
  | (.metadata.annotations["centerpivot.unbounded-cloud.io/agent-info"] // "{}" | fromjson) as $info
  | [.metadata.name, ($info.currentVersion // "no version")]
  | @tsv'
```

A node without a version isn't checked. See
[Troubleshooting](#troubleshooting).

## Common setups

### One image flavor

Name one app in the Site, as in the minimal setup. Its nodes need no `app`
label.

### Several image flavors

Name an app for each flavor in the Site, as in the complete example, and label
each node with its app, in each flavor's MachineConfiguration:

```yaml
apiVersion: unbounded-cloud.io/v1alpha3
kind: MachineConfiguration
metadata:
  name: acl-nvidia-edge
spec:
  template:
    kubernetes:
      nodeLabels:
        unbounded-cloud.io/site: edge
        centerpivot.unbounded-cloud.io/managed: "true"
        centerpivot.unbounded-cloud.io/app: acl-nvidia
```

In a Site with several apps, a node without an `app` label, or with one that
names no app of the Site, isn't updated. A version that fails on one app's nodes
stops only that app: holds are per app ID, in every Site that names it.

### Canaries

There are two ways to let a few nodes try a version first. Use either, or both.

**The canary label.** Nodes labeled `centerpivot.unbounded-cloud.io/canary=true`
go first among the Site's nodes due for a check. If a canary restarts into the
version and doesn't come back healthy, centerpivot holds it and stops that app
in every Site, so no other node starts the update. This orders nodes; it isn't
a gate: a node that was due before the canary may already be updating.

**A canary track.** For a strict gate, put the canaries on a Nebraska group of
their own, with a `track` label, and move the main group's channel to a version
only after the canaries run it:

```yaml
apiVersion: unbounded-cloud.io/v1alpha3
kind: MachineConfiguration
metadata:
  name: acl-edge-canary
spec:
  template:
    kubernetes:
      nodeLabels:
        unbounded-cloud.io/site: edge
        centerpivot.unbounded-cloud.io/managed: "true"
        centerpivot.unbounded-cloud.io/canary: "true"
        centerpivot.unbounded-cloud.io/track: canary
```

### Pause a node

```bash
kubectl label node acl-3 centerpivot.unbounded-cloud.io/paused=true
kubectl label node acl-3 centerpivot.unbounded-cloud.io/paused-   # resume
```

A paused node starts no new update; an update already under way finishes. The
label is on the Node, so a rebuild clears it.

To pause a whole Site, set `maxUnavailable: 0`. To pause every cluster that
uses a Nebraska group, turn the group's updates off in Nebraska.

### Percentages for maxUnavailable

```yaml
spec:
  components:
    centerPivot:
      maxUnavailable: "20%"
```

Use a whole percentage from `"0%"` to `"100%"` without leading zeros. A positive
percentage gives that share of the Site's managed nodes, rounded down to at
least one slot. `"0%"` pauses new updates. For a fixed count, use an unquoted
integer such as `2`. The API server rejects `"2"` even when centerpivot is off.

`maxUnavailable` counts every managed node that's out of service, not only
those centerpivot is updating: nodes that aren't Ready, are cordoned, are being
rebuilt or deleted, or have an unfinished MachineOperation all use a slot. See
[What counts as unavailable](https://unbounded-cloud.io/reference/centerpivot/#what-counts-as-unavailable).

### A private CA for Nebraska

Put the CA's certificates in a ConfigMap in `unbounded-system`, under the key
`ca.crt`, and name it in the Site:

```bash
kubectl -n unbounded-system create configmap nebraska-ca --from-file=ca.crt=nebraska-ca.pem
kubectl patch site edge --type merge -p '{"spec":{"components":{"centerPivot":{"caConfigMap":"nebraska-ca"}}}}'
```

centerpivot reads the ConfigMap each time it talks to Nebraska, so updating it
takes effect at once. While it, or its `ca.crt`, is missing, no node is checked.

`trident-acl-agent` doesn't read this ConfigMap: it runs on the host. Each ACL
host must trust the CA in its own system certificate store too.

### Clusters with Karpenter or the Cluster Autoscaler

There's nothing to set. A drained node is empty, which Karpenter's
consolidation and the Kubernetes Cluster Autoscaler's scale-down both look for,
and an autoscaler that removes a held node can delete its Machine, and the hold
with it. So while a node uses its
Site's update slot, and while it's held, until you clear the hold, centerpivot
sets both autoscalers' annotations on it, each with a marker of its own:

- `karpenter.sh/do-not-disrupt: "true"`, with
  `centerpivot.unbounded-cloud.io/do-not-disrupt`;
- `cluster-autoscaler.kubernetes.io/scale-down-disabled: "true"`, with
  `centerpivot.unbounded-cloud.io/scale-down-disabled`.

Each autoscaler reads only its own. centerpivot removes each afterward. If
something removes one while centerpivot's marker for it is still there,
centerpivot sets it again. If you set one on a node yourself, centerpivot
leaves that one alone, even set to `"false"`, which leaves the node to that
autoscaler: each honors only `"true"`.

A held node therefore stays out of the autoscalers' consolidation and
scale-down until you [clear the hold](#clear-a-hold), unless you set one of
their annotations to something else.

### Shorter update timeouts

If your Nebraska groups' update timeout can't be raised, shorten the deadlines
to fit. For a 60-minute group timeout, for example:

```yaml
spec:
  components:
    centerPivot:
      updateTimeout: 60m
      statusDeadline: 2m
      drainDeadline: 8m
      restartDeadline: 8m
```

40 minutes, plus twice 2, plus 8 and 8, is 60 minutes, which fits. Make sure
your nodes can drain and restart within those deadlines: a node that doesn't
come back by `restartDeadline` is held, and stops its app.

## Watch a rollout

### Node states

Each Machine's `centerpivot.unbounded-cloud.io/state` annotation records where
its node is in its update. The full state and free text in `reason`, Events,
logs and condition messages can include the Nebraska URL and its secret.
Inspect them privately and redact sensitive values before sharing. List the
phases and target versions:

```bash
kubectl get machines -o json | jq -r '
  .items[]
  | (.metadata.annotations["centerpivot.unbounded-cloud.io/state"] // "{\"phase\":\"Idle\"}"
     | try (fromjson | if type == "object" then . else {} end) catch {}) as $s
  | [.metadata.name, ($s.phase // "Unreadable"), ($s.targetVersion // "-")]
  | @tsv'
```

```
acl-1   Idle       3.20261129.1
acl-2   Draining   3.20261129.1
acl-3   Idle       -
```

A node moves through Checking, Staging, Draining, Finalizing, Restarting, and
Recovering, then back to Idle. `reason` says what its last step found, or why
it's held. Inspect one node's progress without printing free text or URLs:

```bash
kubectl get machine acl-2 -o jsonpath='{.metadata.annotations.centerpivot\.unbounded-cloud\.io/state}' \
  | jq '{phase, since, site, lastCheck, targetVersion, attempts, keepTaint, workloads,
         grantAt: .grant.at, confirmAt: .confirm.at, endGrantAt: .endGrant.at, endingSince}'
```

While a node drains and restarts, it carries the taint
`centerpivot.unbounded-cloud.io/updating:NoSchedule`, and its Node's
`centerpivot.unbounded-cloud.io/agent-info` annotation shows the version it
runs.

### The CenterPivotReady condition

```bash
kubectl get site edge -o jsonpath='{.status.conditions[?(@.type=="CenterPivotReady")]}' | jq .
```

The table assumes one Machine per Node. With [duplicate mappings](#duplicate-machine-mappings),
a grant may block updates, but the condition alone doesn't tell you whether
other nodes are still blocked. Check `centerpivot_updates_blocked` too.

| Status and reason | Meaning |
|---|---|
| `True`, `Reconciled` | Running, and no hold stops an app. The message names a node held on its own, if there is one. |
| `False`, `UpdatesHeld` | A node didn't come back healthy after finalize or its workloads didn't recover, so no node of its app starts an update. |
| `False`, `GrantsNotEnded` | centerpivot hasn't been able to report a stopped update to Nebraska for 10 minutes, so no update starts from that Nebraska. |
| `True`, `Disabled` | No Site enables centerpivot. |

centerpivot runs once for the cluster, so every Site shows the same condition.

### Metrics

The active replica serves Prometheus metrics on port 8080. Find it from its
leader election Lease:

```bash
LEADER=$(kubectl -n unbounded-system get lease centerpivot-controller \
  -o jsonpath='{.spec.holderIdentity}' | cut -d_ -f1)
kubectl -n unbounded-system port-forward "pod/$LEADER" 8080:8080
```

Then, in another terminal:

```bash
curl -s localhost:8080/metrics | grep '^centerpivot_'
```

| Metric | Shows |
|---|---|
| `centerpivot_nodes{site,app,version}` | Managed nodes by the version they run: the rollout's progress. |
| `centerpivot_updating_nodes{site,phase}` | Nodes updating now, by phase. |
| `centerpivot_held_nodes` | Held nodes. |
| `centerpivot_updates_blocked{site,reason}` | `1` while a Site's due nodes can't start, and why: `held`, `unavailable`, `ending_grants`, `configuration_error`, or `invalid_settings`. |
| `centerpivot_phase_seconds{site,app,phase,next}` | How long each phase took. |

When `centerpivot_updates_blocked` is `1`, check its reason:

- `unavailable`: Check for an updating taint even on an Idle node. The node
  still uses a slot until the taint is gone.
- `configuration_error`: Check the active replica's log for a Machine whose
  Node is missing and restore access to its MachineConfigurationVersion. If
  the read was needed to identify the Site, all Sites wait and the scheduler
  keeps its last complete metrics instead.
- `ending_grants`: A duplicate Machine's grant stops blocking other nodes
  after the owning Site's `updateTimeout`, even though cleanup still waits.

The same replica's log records each phase change:

```bash
kubectl -n unbounded-system logs "$LEADER" | grep 'Node moved to a new phase'
```

### Alert on stalled or failing rollouts

Use these example PromQL expressions per cluster. Adjust the thresholds for
your fleet and maintenance windows:

| Alert when | Expression | Response |
|---|---|---|
| Due nodes have no slots for 30 minutes (`for: 30m`) | `max by (site) (centerpivot_updates_blocked{reason="unavailable"}) == 1` | Exclude planned pauses, then [account for the slots](#the-site-has-no-free-slots). |
| A grant blocks due nodes for 10 minutes (`for: 10m`) | `max by (site) (centerpivot_updates_blocked{reason="ending_grants"}) == 1` | Check [grants and Machine mappings](#grantsnotended) across Sites sharing that Nebraska. |
| Three or more nodes are held | `max(centerpivot_held_nodes) >= 3` | [Check for a shared failure](#several-nodes-are-held-individually), even with `CenterPivotReady=True`. |

`unavailable` only appears when a node is due and **no** node in the Site is
updating. `ending_grants` also needs a due node. A missing series doesn't
prove all is well: check the leader, Machine states and `CenterPivotReady` too.
The held count includes both kinds of hold. To narrow down a burst by Site,
app and phase, look at transitions into `Held` over the last hour:

```promql
sum by (site, app, phase) (increase(centerpivot_phase_seconds_count{next="Held"}[1h]))
```

This counts transitions, not distinct nodes. A new series may miss its first
transition between scrapes. Confirm the affected Machines with the
[hold list](#clear-a-hold).

### Events

centerpivot records Events on each Node, in the `default` namespace:

```bash
kubectl events -n default --for node/acl-2
kubectl get events -n default --field-selector reason=DrainBlocked
```

Look for `UpdateGranted` and `Updated` as nodes update; `UpdateEnded`,
`NextGrantEnded`, and `LateUpdateEnded` when centerpivot ends a grant in
Nebraska; and the Warning Events `DrainBlocked`, `DrainDeadline`,
`NebraskaUnreachable`, `NebraskaCAUnusable`, `WorkloadsNotRecovered`, and
`GrantNotEnded`. The reference lists
[every Event](https://unbounded-cloud.io/reference/centerpivot/#events).

## Clear a hold

centerpivot holds a node when its update fails in a way trying again won't fix,
and doesn't retry it until you clear the hold. List the held nodes:

```bash
kubectl get machines -o json | jq -r '
  .items[]
  | .metadata.annotations["centerpivot.unbounded-cloud.io/state"] as $raw
  | select($raw != null)
  | (try ($raw | fromjson) catch null) as $s
  | if ($s | type) != "object" or ($s.phase | type) != "string" or $s.phase == "" then
      [.metadata.name, "Unreadable"]
    elif $s.phase == "Held" then
      [.metadata.name, $s.site, $s.targetVersion, ($s.heldApp // "this node only"),
       (if $s.keepTaint then "tainted" else "" end)]
    else empty end | @tsv'
```

Treat `Unreadable` as a hold. Investigate the host and any outstanding grant
before removing an annotation that can't be read.

There are two kinds of hold:

1. **A node hold** stops only that node. Its update stopped before it restarted,
   for example because its `trident-acl-agent` didn't answer, or three attempts
   failed. Fix what kept the update from running.
2. **An app hold** stops every node of the app, in every Site. The node didn't
   come back healthy after finalize or its workloads didn't recover, so the version
   may be bad. Before you clear it, move the Nebraska channel off that version,
   or publish a fixed one: otherwise the node, and every other node of the app,
   is offered the same version again.

A held node marked `tainted` may start from the new version at its next
restart. This includes a timeout without a final commit in Restarting, or a
missing or rebuilt Node that times out in Finalizing. centerpivot keeps the
taint and counts the node against `maxUnavailable` until you clear the hold.
Check the host's boot state and the agent's journal before you clear it.

A node held after its `finalize` was requested may still restart into the new
version on its own, since `trident-acl-agent` resumes a finalize it began. If it
does, centerpivot ends any grant the agent's report of the update took in
Nebraska, with a `LateUpdateEnded` Event, and the node stays held.

Every held node keeps the autoscalers' annotations until you clear the hold, so
neither Karpenter's consolidation nor the Cluster Autoscaler's scale-down
removes it before you've looked.

Then:

1. Wait until the hold has nothing left to finish: the state has no `endGrant`,
   which is a stopped update centerpivot is still reporting to Nebraska, and no
   `workloads`, which are moved workloads that haven't recovered. The
   `CenterPivotReady` message says what a held node is still waiting for.

   ```bash
   kubectl get machine acl-2 -o jsonpath='{.metadata.annotations.centerpivot\.unbounded-cloud\.io/state}' \
     | jq '{phase, heldApp, keepTaint, endingGrant: (.endGrant != null), workloads}'
   ```

2. Remove the state annotation:

   ```bash
   kubectl annotate machine acl-2 centerpivot.unbounded-cloud.io/state-
   ```

centerpivot removes the node's taint, and the autoscalers' annotations it set,
and checks the node again as soon as a slot is free, starting its attempts
from zero. Only centerpivot may set or change the state annotation; you can only
remove it.

## Turn centerpivot off

Turn a Site's centerpivot off only when no update is under way and no node has
a grant left to end in Nebraska, not merely when every node is Idle: an Idle or
Held node may still be reporting a stopped update to Nebraska. When a Site is
turned off, centerpivot leaves its nodes as they are:

- A node partway through an update keeps its taint, and the autoscalers'
  annotations.
- A held node keeps its taint, if it has one, and the autoscalers' annotations.
- The Site's grants left to end are set aside: nothing reports them to Nebraska
  until the Site is on again, and Nebraska counts them as in progress until the
  group's update timeout. They don't keep other Sites that use the same
  Nebraska from updating.

1. Stop new updates in the Site:

   ```bash
   kubectl patch site edge --type merge -p '{"spec":{"components":{"centerPivot":{"maxUnavailable":0}}}}'
   ```

2. Check for updates, outstanding grants, grant finalizers, moved workloads,
   holds and unreadable state. Check **all** Machines before disabling or
   deleting the last enabled Site, including Machines without a Site label.
   This prints the Machine, Site, phase and any grant finalizer:

   ```bash
   kubectl get machines -o json | jq -r '
     .items[].metadata
     | (.annotations["centerpivot.unbounded-cloud.io/state"] // "{\"phase\":\"Idle\"}"
        | try (fromjson | if type == "object" then . else {} end) catch {}) as $s
     | ((.finalizers // []) | index("centerpivot.unbounded-cloud.io/grant") != null) as $finalized
     | select($finalized or $s.phase != "Idle" or $s.grant or $s.confirm or $s.endGrant or ($s.workloads | length > 0))
     | [.name, ($s.site // .labels["unbounded-cloud.io/site"] // "?"), ($s.phase // "Unreadable"),
        (if $finalized then "grant finalizer" else "" end)] | @tsv'
   ```

   Wait for updates and workload recovery to finish. Investigate unreadable
   state and [stuck grants](#grantsnotended) before proceeding. `Idle` alone
   doesn't mean the Machine is safe to delete.

3. [Resolve holds](#clear-a-hold) while centerpivot is still running. Repeat
   the check until the Site is clear. Verify that the affected Nodes no longer
   have an update request, updating taint or centerpivot's autoscaler markers:

   ```bash
   kubectl get nodes -o json | jq -r '
     .items[] | .metadata.annotations as $a
     | select(any(.spec.taints[]?; .key == "centerpivot.unbounded-cloud.io/updating") or
              $a["centerpivot.unbounded-cloud.io/update-request"] or
              $a["centerpivot.unbounded-cloud.io/do-not-disrupt"] or
              $a["centerpivot.unbounded-cloud.io/scale-down-disabled"])
     | .metadata.name'
   ```

4. Turn it off:

   ```bash
   kubectl patch site edge --type merge -p '{"spec":{"components":{"centerPivot":{"enabled":false}}}}'
   ```

When no Site enables centerpivot, the operator removes its Deployment,
DaemonSet, RBAC, and admission policies. To stop the host agent configuring
`trident-acl-agent`, remove the managed label from the nodes'
MachineConfiguration; the host agent removes its configuration the next time
each node's machine starts.

When planning to remove the Deployment, the operator logs counts and an
example Machine if it sees unfinished work, grant finalizers or holds. The
warning doesn't block removal or clean up Machines. Check the operator logs
even if the last Site was deleted:

```bash
kubectl -n unbounded-system logs -l app.kubernetes.io/name=unbounded-operator --since=1h --tail=-1 \
  | grep 'Disabling centerpivot'
```

If you stopped mid-update, repeat the checks above. Inspect the host first:
a finalize already started can still reboot it. When safe, re-enable the
original Site with `maxUnavailable: 0` to let existing work finish without
starting new checks. If you must leave it off, see [Machine deletion](#deleting-a-machine-hangs)
for stranded finalizers. Only after verifying the host and workloads are
healthy and the agent has stopped acting on the request, remove leftover
Node settings as needed:

```bash
kubectl taint node acl-2 centerpivot.unbounded-cloud.io/updating:NoSchedule-
kubectl annotate node acl-2 centerpivot.unbounded-cloud.io/update-request-
kubectl annotate node acl-2 karpenter.sh/do-not-disrupt- centerpivot.unbounded-cloud.io/do-not-disrupt-
kubectl annotate node acl-2 cluster-autoscaler.kubernetes.io/scale-down-disabled- centerpivot.unbounded-cloud.io/scale-down-disabled-
```

Only remove an autoscaler's annotation where centerpivot's marker for it,
`centerpivot.unbounded-cloud.io/do-not-disrupt` or
`centerpivot.unbounded-cloud.io/scale-down-disabled`, shows centerpivot set it.

## Troubleshooting

### No node updates

Check `centerpivot_updates_blocked`, the `CenterPivotReady` condition, and the
nodes' states. Then:

| What you see | Why | What to do |
|---|---|---|
| A node has no state annotation | It's never been checked: it isn't labeled managed, has no `agent-info` with a version, is paused, or is unavailable, or the Site has no free slot. A node whose Node and Machine name no Site is in none, and is never checked. | Check its labels and `agent-info`, and `centerpivot_updates_blocked`. |
| A node's `agent-info` is missing | `centerpivot-node-info` isn't running on it. | See [node-info doesn't start](#node-info-doesnt-start). |
| A node's `agent-info` has no `currentVersion` | The host's os-release has no `IMAGE_VERSION`, or it isn't strict semver. | Move the node to an image that sets it. |
| State reason `Nebraska didn't offer a newer semver version` | centerpivot couldn't verify the grant was an upgrade. | Compare the package version with `agent-info`. Check that both are strict semver and differ before the `+`. |
| State reason `the recorded check doesn't match ...` or `the recorded stage request isn't an upgrade` | The Node or host changed, or the running version advanced before the request reached the Node. | Check the Node's UID and the `machineId` and `currentVersion` in `agent-info`. The next check starts fresh. |
| `centerpivot_updates_blocked` reason `unavailable` | Nodes that aren't Ready, are cordoned, are held with their taint, are being rebuilt, or have an unfinished MachineOperation use every slot. | Bring them back, or raise `maxUnavailable`. With `maxUnavailable: 0`, this is expected. |
| Reason `invalid_settings` | The Site's settings aren't valid. An older Site may have a `maxUnavailable` string such as `"2"` or `"101%"`. The active replica logs `No update starts in a Site whose settings aren't valid`. | Fix the setting. |
| Reason `ending_grants` | A node in a Site that enables centerpivot has a stopped update centerpivot hasn't reported to this Nebraska yet. | See [GrantsNotEnded](#grantsnotended). |
| Reason `held` | A hold stops the app. | [Clear the hold](#clear-a-hold). |
| State reason `the node has no centerpivot.unbounded-cloud.io/app label, and the Site has 2 apps` | The Site has several apps. | Label the node with its app. |
| State reason `the node has no track, and app ... no default track` | Neither the app nor the node names a track. | Set the app's `defaultTrack`, or the node's `track` label. |
| State reason `Nebraska refused the update check: ...` | Nebraska's status says why: `error-updatesDisabled`, also outside office hours; `error-maxUpdatesPerPeriodLimitReached`, `error-maxConcurrentUpdatesLimitReached`, or `error-maxTimedOutUpdatesLimitReached`, the group's rollout limits; or another error, as when Nebraska can't find the app, the group for the track, or a package. | Check the app and group in Nebraska. The node is checked again after `checkInterval`. |
| State reason `Nebraska's answer to the update check offered no update the node can use, though it may have granted one, which is ended: ...` | Nebraska accepted the check but answered with an error in place of an update, as when it can't describe the package it granted. centerpivot ended whatever grant the check may hold. | Check Nebraska's log, and the package. |
| State reason `the update check failed: ...` | The check may have reached Nebraska, but its answer was an HTTP 5xx, empty, unreadable, or lost. centerpivot ended whatever grant the check may have taken. | Check Nebraska's log, and anything in front of it, such as a load balancer. |

### The Site has no free slots

Check the budget first. An omitted `maxUnavailable` means one slot; `0` or
`"0%"` intentionally pauses new checks. For a percentage, count managed
nodes, including ones being rebuilt. `centerpivot_nodes` alone misses nodes
without a reported version.

```bash
kubectl get site edge -o json | jq '.spec.components.centerPivot.maxUnavailable // 1'
kubectl get nodes -l centerpivot.unbounded-cloud.io/managed=true -L unbounded-cloud.io/site
kubectl get machines -o json | jq -r '
  .items[] | [.metadata.name, .metadata.labels["unbounded-cloud.io/site"],
              .spec.kubernetes.nodeRef.name, .metadata.deletionTimestamp] | @tsv'
kubectl get machineoperations -o json | jq -r '
  .items[] | select(.spec.machineRef and (.spec.suspend | not))
  | select(.status.phase != "Complete" and .status.phase != "Failed")
  | [.spec.machineRef, .metadata.name, .status.phase] | @tsv'
```

Match Machines to Nodes by `nodeRef.name`, falling back to the Machine name.
Look for missing, NotReady or cordoned Nodes, deleting Machines, and unfinished
maintenance on the same Machines. A node counts once even if several apply.
Check [Machine state](#node-states) for a hold with `keepTaint` or an Idle or
Held node with `workloads` still recovering. Repair the node, finish the
maintenance or restore workload availability before increasing the budget.
Verify that checks resume by watching `lastCheck` advance. If a phase never
changes, check for [duplicate mappings](#duplicate-machine-mappings) too.

### Several nodes are held individually

A common staging failure can hold one node after another without stopping
the app. `CenterPivotReady` can stay true and `reason="held"` can be absent.
Compare the [held Machines](#clear-a-hold) with no `heldApp` by Site, target
version and reason. If failures repeat, pause new checks in each affected
Site, recording the old budget first:

```bash
kubectl get site edge -o json | jq '.spec.components.centerPivot.maxUnavailable'
kubectl patch site edge --type merge -p '{"spec":{"components":{"centerPivot":{"maxUnavailable":0}}}}'
```

For failures across clusters, pause the affected Nebraska group too. Work in
progress can still finish. Compare `journalctl -u trident-acl-agent --since '1 hour ago'`
on affected and healthy hosts. Check the shared package, download path and
host trust store for stage failures, or PodDisruptionBudgets and spare capacity
for repeated drain failures. After fixing the cause:

1. Isolate one node on a [canary track](#canaries). Keep the main group off
   or [pause](#pause-a-node) the other nodes. Clear the canary's hold once safe.
2. Enable the canary's Nebraska group and give its Site enough budget for one
   free slot after accounting for unavailable nodes. `maxUnavailable: 0`
   prevents even the canary from starting.
3. Verify the canary is Ready on the target version, its workloads have
   recovered and its grant has ended. Then restore the groups, node labels
   and Site budgets (merge patch with `null` for an omitted budget), and
   [resolve remaining holds](#clear-a-hold) individually.

### DrainBlocked

The node's pods can't all be evicted now, so centerpivot didn't check it. The
Event's message names the pod: a PodDisruptionBudget that allows no eviction, a
pod with `emptyDir` data, or a pod with no controller. Fix the workload or its
budget, or set `deleteEmptyDirData` or `movePodsWithNoController`. The node is
checked again after `checkInterval`.

### NebraskaUnreachable or NebraskaCAUnusable

The check didn't reach Nebraska, so no update started. Check that
`nebraskaURL` is Nebraska's Omaha update endpoint, such as
`https://nebraska.example.com/v1/update`: an HTTP 4xx, or an answer that's
plainly not Omaha, such as a web page or JSON, usually means the URL's path is
wrong. Check that its name resolves from the cluster, and that its certificate
is signed by the system's CAs or by the `ca.crt` in the Site's `caConfigMap`, in
`unbounded-system`.

### A node is held

The hold's reason says why:

| Reason starts with | What to look at |
|---|---|
| `the agent didn't answer the stage request` | `trident-acl-agent` isn't running, or isn't configured. On the host, check `systemctl status trident-acl-agent` and its journal, and look in the host agent's journal for `Not configuring trident-acl-agent` or `trident-acl-agent isn't installed`. The host agent needs kubelet to join with a bootstrap token. |
| `the agent didn't answer the finalize request`, or `the agent didn't finish the ... request` | The agent stopped answering, is stuck, or keeps restarting. Check its journal on the host. After a finalize, the node keeps its taint. |
| `the agent refused the stage request` | The agent found the request invalid and the repeat check offered no different upgrade. Check the agent's journal and the channel's version. |
| `finalizing ... failed: AgentInternalError`, or `the node didn't restart into ... after its finalize` | The node may start from the new version at its next restart, so it keeps its taint. Look at the host before you clear the hold. |
| `...; 3 attempts at ... failed` | The update kept failing on this node: a stage or finalize the agent reported failed, or a drain that missed its deadline (see [DrainBlocked](#drainblocked)). The first part says which. |
| `the node didn't boot ..., and went back to its old version` | The new version didn't boot on this node. Look at the image before you move on. This stops the app. |
| `committing ... failed` | The agent couldn't commit the new version after the restart. This stops the app. |
| `the node didn't come back in time, without ...` | The node didn't come back by `restartDeadline`. The reason lists what was missing: `the Node`, `the commit status`, `agent-info showing` the version, or `Ready`. If it's `agent-info`, the Nebraska package's version may not match the image's `IMAGE_VERSION`, or `centerpivot-node-info` isn't running; with Trident before 0.31.0, a fallback to the old version also looks like this. This stops the app. |
| `the workloads moved off the node didn't recover in time` | The moved workloads still had too few available pods after `recoveryDeadline`. Check the pods. This stops the app. |
| `couldn't verify workload recovery by the deadline` | centerpivot couldn't read workload availability after `recoveryDeadline`. Check the controller logs for the read error. This stops the app. |
| `the Node is gone, and didn't come back in time` | The Node was deleted during the update, and no new one registered by `restartDeadline`. |
| `the Node was rebuilt during finalize` | The replacement Node didn't report a final commit in time. A matching commit `InProgress` shows the host rebooted, so centerpivot also stops the app in that case. Check the host before clearing the hold. centerpivot won't replay the old request on a replacement Node. |

Then [clear the hold](#clear-a-hold).

A `LateUpdateEnded` Event on a held node means it restarted into the new
version after it was held, and centerpivot ended any grant its agent's report
took. The node is still held: check that it runs the new version and is
healthy, then clear the hold.

### GrantsNotEnded

An `endGrant` in an enabled Site may block new checks in **every Site using the
same Nebraska URL**. After 10 minutes from `endingSince`, the condition names
the oldest stuck grant unless an app hold takes precedence. Find all pending
reports, including on Idle or Held Machines:

```bash
kubectl get machines -o json | jq -r '
  .items[].metadata
  | (.annotations["centerpivot.unbounded-cloud.io/state"] // "{}" | fromjson?) as $s
  | select($s.endGrant?)
  | [.name, $s.site, $s.phase, $s.endGrant.at, $s.endingSince] | @tsv'
kubectl get events -n default --field-selector reason=GrantNotEnded
```

Check the [leader's logs](#metrics), connectivity to the original Nebraska
endpoint and the Site's `caConfigMap`. Don't send an update check as a probe:
it can take a grant. A successful failure report produces `UpdateEnded`.
With one Machine per Node, if reporting still fails, centerpivot lets go on a
pass after `updateTimeout` from **`endGrant.at`**, not `endingSince`, and emits
`GrantNotEnded`. Nebraska may still count it until the group's own timeout.
If the Site is disabled, the grant is set aside instead. If retries never
happen, check the mapping.

### Duplicate Machine mappings

If two Machines name one Node, centerpivot can't report its grant or remove
the finalizer, even after `updateTimeout`. This can stall an update **before**
there's an `endGrant`, so `GrantsNotEnded` need not appear. Check across Sites,
including deleting Machines. This prints each ambiguous Node and its Machines:

```bash
kubectl get machines -o json | jq -r '
  def node: (.spec.kubernetes.nodeRef.name | select(. != "")) // .metadata.name;
  .items | group_by(node)[] | select(length > 1)
  | [(.[0] | node), .[].metadata.name] | @tsv'
```

Verify the host identity and Machine ownership with the provisioner. Correct
the stale or incorrect mapping at its source, preserving the genuine Machine
and its state. Don't delete a Machine just to break the tie. Once exactly one
Machine names the Node, verify that reconciliation resumes and the grant
finalizer clears. If the mapping is unexpected, investigate who created it.

### node-info doesn't start

`centerpivot-node-info` reads the host's machine ID from
`/run/unbounded/host/machine-id`, which the host agent binds into ACL nodes'
nspawn machines. If its pod is stuck creating because that path doesn't exist,
the node isn't an ACL node in nspawn isolation, or its machine was set up before
its host agent bound the file; rebuilding the node binds it. Its logs report any
other problem:

```bash
kubectl -n unbounded-system logs -l app.kubernetes.io/name=centerpivot-node-info --prefix
```

### Deleting a Machine hangs

Check `.metadata.finalizers` and `.metadata.deletionTimestamp`. For
`centerpivot.unbounded-cloud.io/grant`, first rule out [duplicate mappings](#duplicate-machine-mappings).
With the Site enabled, let centerpivot [end the grant](#grantsnotended).
If another Site still runs centerpivot, it can release a deleting Machine in
a disabled Site without reporting the grant. With the last Site off, no
controller remains to release it, even after Nebraska times out.

Only if centerpivot must stay off, the Machine is already being deleted and
you've confirmed the host is safe to retire, remove just this finalizer.
This loses the local record when deletion completes; Nebraska can count an
unreported grant as timed out. Review the Machine again if the write conflicts:

```bash
kubectl get machine acl-2 -o json \
  | jq 'select(.metadata.deletionTimestamp) | .metadata.finalizers -= ["centerpivot.unbounded-cloud.io/grant"]' \
  | kubectl replace -f -
```

### Writes to a Machine are refused

`only centerpivot may set or change a Machine's centerpivot.unbounded-cloud.io/state annotation`
means something tried to write the state annotation: an edit, or a restore or
GitOps tool that applies Machines with their annotations. Leave the annotation
out of what you apply. To clear a hold, remove it.

### A Site update is refused

`updateTimeout must fit staging (20m plus statusDeadline), drainDeadline, finalizing (10m plus statusDeadline), restartDeadline, and 10m to spare`
means the deadlines don't fit. Raise `updateTimeout`, within the Nebraska
groups' update timeout, or shorten the deadlines.

## Run a demo with the end-to-end harness

The repository's end-to-end harness runs centerpivot for real on your machine:
two ACL VMs join a kind cluster as Unbounded nodes, and centerpivot updates them
from a real Nebraska, built from source, through `trident-acl-agent` and
Trident. It shows a rollout, and each kind of failure, end to end.
Its [README](https://github.com/Azure/unbounded/blob/main/hack/acl-abupdate/README.md#centerpivots-end-to-end-test)
has every detail.

### Requirements

1. Linux on x86-64 with KVM: `/dev/kvm` readable and writable. The harness runs
   two VMs of 4 GiB each, and needs about 20 GiB of disk.
2. `qemu-system-x86_64`, `qemu-img`, OVMF firmware, `ssh`, `setsid`, `openssl`,
   and one of `xorriso`, `genisoimage`, `mkisofs`, or `bsdtar`.
3. `podman`, `kind`, `kubectl`, and `go`; `sudo` without a password prompt, for
   kind on root Podman; and `fs.inotify.max_user_instances` of at least 512.
   Building the operator's image downloads Go modules and packages, and the
   harness downloads Helm if it can't find one.
4. ACL images in an OCI registry: a KVM installer ISO of the base build, and
   COSIs of the base build and a later one. For Azure Container Registry, `az`,
   logged in with permission to pull.

Say where the images are:

```bash
export ACL_AB_REGISTRY=<registry>.azurecr.io/<namespace>
export ACL_AB_ISO_REPO=<installer ISO repository>
export ACL_AB_COSI_REPO=<COSI repository>
export ACL_AB_BASE_TAG=<build to install>
export ACL_AB_UPDATE_TAG=<later build to update to>
unset ACL_AB_BASE_COSI ACL_AB_UPDATE_COSI
```

### Bring it up

```bash
hack/acl-abupdate/centerpivot_e2e.py up
```

`up` builds the host agent, `kubectl-unbounded`, machina, centerpivot, and the
Unbounded operator from your checkout, and Nebraska from source. It creates the
kind cluster `acl-e2e` and installs the operator, which installs machina, and
centerpivot once Site `e2e` enables it. It boots the VMs `acl-e2e-1` and
`acl-e2e-2`, and joins them with
`centerpivot.unbounded-cloud.io/managed=true`, gives them a MachineConfiguration
with their labels, turns centerpivot on for the Site, paused, with the CA
ConfigMap `centerpivot-e2e-ca`, and checks that each node's `trident-acl-agent`
is configured and its `agent-info` published. It then saves both VMs as the
snapshot `joined`, which every scenario starts from. `up --direct` installs
centerpivot and machina from their manifests instead, without the operator.
Everything lives in
`.vm/centerpivot-e2e`, or the new or empty directory `CP_E2E_STATE_DIR` names.

### Run a scenario

```bash
hack/acl-abupdate/centerpivot_e2e.py scenarios       # list them
hack/acl-abupdate/centerpivot_e2e.py run rolling     # one
hack/acl-abupdate/centerpivot_e2e.py run             # all of them
```

| Scenario | What happens |
|---|---|
| `rolling` | Both nodes update, one at a time, while a Deployment with a PodDisruptionBudget stays available. An unfinished MachineOperation uses the Site's one slot until it's deleted. |
| `silent-agent` | One node's agent doesn't answer, so it's held on its own, and the other node updates. |
| `blocked-drain` | A PodDisruptionBudget blocks the drain past its deadline, which fails the attempt; the next attempt updates the node. |
| `finalize-hold` | A node's agent stops answering after it stages, so it's held with its taint, which keeps the Site's one slot; once the hold is cleared, both nodes update. |
| `boot-failure` | A node's first boot of the new version fails, and it falls back, so it's held, which stops its app. |
| `rebuild` | Nodes are rebuilt before and during their updates, and both still update from their new machines. |
| `next-grant` | Nebraska's channel moves on during an update, so the agent's report takes the next version's grant, which centerpivot ends. |

Each scenario restores both VMs to `joined`, makes a Nebraska app of its own,
whose group has a 120-minute update timeout and safe mode off, and turns
centerpivot on in Site `e2e` with short deadlines:

| Setting | Value |
|---|---|
| `maxUnavailable` | 1 |
| `checkInterval` | 2m |
| `updateTimeout` | 60m |
| `statusDeadline` | 2m |
| `drainDeadline` | 4m |
| `restartDeadline` | 8m |
| `recoveryDeadline` | 5m |
| `settleTime` | 30s |

The `rebuild` scenario allows 20 minutes to restart, and an `updateTimeout` of
75 minutes, since the restart deadline also covers a Node rebuilt during an
update.

### What to watch

While a scenario runs, watch from another terminal:

```bash
watch -n 10 hack/acl-abupdate/centerpivot_e2e.py status

export KUBECONFIG=$PWD/.vm/centerpivot-e2e/kubeconfig
kubectl events -n default --watch
kubectl get nodes -w
```

`status` shows each node's phase, version, taint, and reason, and how to SSH to
its VM. The commands in [Watch a rollout](#watch-a-rollout) work against the
cluster too, including `CenterPivotReady`, which the operator writes on Site
`e2e`. With `up --direct`, nothing writes it.

Each `run` writes `.vm/centerpivot-e2e/runs/<time>/`: `results.json`, with every
check, and for each scenario a `timeline.json` of every node's phase every 5
seconds, Nebraska's view of each instance in `nebraska.json`, every Omaha
request and answer in `omaha.json`, and diagnostics from the cluster and
Nebraska, with the VMs' journals after a failure.

### Drive it by hand

`run` takes each scenario from start to end. To go one step at a time, set
labels and settings yourself, inject a failure, or look at a hold before
clearing it, use the harness's interactive tool:

```bash
hack/acl-abupdate/pivot.py demo            # a menu, beside a live view of the rollout
hack/acl-abupdate/pivot.py demo rolling    # the same, walking the rolling scenario
hack/acl-abupdate/pivot.py demo stop
```

It opens a tmux session with three panes: a menu, or a walkthrough of a
scenario that pauses before each step; a live view of each node's phase, hold,
and grant, and of `CenterPivotReady`; and the harness's front, which serves the
update and records each Omaha request. Without tmux, run `pivot.py` for the
menu, `pivot.py watch`, and `pivot.py serve` in terminals of their own. The
harness's README describes every command.

### Tear it down

```bash
hack/acl-abupdate/centerpivot_e2e.py down
```

`down` removes the VMs, the cluster, and Nebraska, and keeps the runs'
artifacts. To bring it up, run every scenario, and tear it down in one go, run
`hack/acl-abupdate/centerpivot_e2e.py test`; `test --keep` leaves it up.

## See also

- [centerpivot reference](https://unbounded-cloud.io/reference/centerpivot/)
- [Node Operations](https://unbounded-cloud.io/guides/operations/node-operations/)
- [Workload Overrides](https://unbounded-cloud.io/reference/workload-overrides/)
- [Nebraska](https://github.com/flatcar/nebraska)
