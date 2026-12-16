# Centerpivot on independently provisioned workers

**Proposal.** A host can already choose the prefix that `trident-acl-agent`
watches. The controller still needs a Machine for each host and a Site for
its rollout policy. This proposal describes how an installation could run
without those resources. It introduces no new requirement for existing Sites.

## The problem

Consider two workers with `maxUnavailable: 1`. The first has been drained and
asked to restart. Its Node disappears. If the scheduler lists only Nodes, it
now sees one healthy worker and might restart that one too. Even if nothing
is updating, an absent worker might be using the pool's only spare slot.

The controller needs a list of expected hosts that survives Node deletion,
including hosts that have never joined. It also needs to remember exactly
what it authorized before a restart. A label selector over live Nodes cannot
provide either guarantee.

## Proposed installation

Choose one inventory source at installation. In the existing mode Machines
provide inventory and state, and Sites provide policy. In independent mode
use a dedicated namespace, a policy ConfigMap and one enrollment ConfigMap
per host. Do not discover a mode by probing for CRDs: installing or removing
a CRD must never change which controller owns work in progress.

Both modes use the same scheduler, reconciler, drain, Nebraska client, Node
annotations, and recovery rules. Resolve inventory and policy before scheduling
and persist the resulting state through the selected inventory source. Keep
the protocol prefix fixed across the installation. The host owner configures
Trident and supplies access to host identity and version for node-info.

### Inventory and policy

An administrator or provisioning controller enrolls each host **before**
enabling the pool. The record has a stable name derived from the host's
Nebraska machine ID, the expected Node name and a policy name. It has no Node
owner reference. The provisioner owns these inputs and requests retirement;
only centerpivot writes the serialized update state and its finalizer. Bind
each record to one immutable host identity. Reusing a Node name does not
transfer enrollment or permission to restart.

The policy names an availability budget, Nebraska endpoint, apps, tracks and
deadlines, using the same defaults and validation as a Site. A Node label
selector may narrow eligibility within a pool. Removing a label prevents new
work; it does not retire a host, cancel recovery or change the denominator of
the budget. Keep a host charged to its original pool through recovery. Require
an idle host and explicit reassignment to move it between pools.

Before granting a slot, list the expected hosts and match each to its Node,
using the host identity published in `agent-info`. Count an absent, unready,
cordoned, draining or otherwise unavailable host once. A host with no identity
yet is unavailable. Duplicate names or identities, missing policies, malformed
records or an incomplete inventory read block new work in every affected pool.
If the affected pools cannot be determined, block new work across the installation.
Continue reconciling known grants and holds. The provisioner must retain the
original policy and CA until cleanup finishes.

### State and identity

| Storage | Survives Node deletion | Tradeoff |
|---|---|---|
| Machine annotation | Yes | Keep for existing installations; requires a Machine lifecycle owner. |
| Node annotation alone | No | Loses both inventory and the outstanding grant. A Node finalizer could block worker replacement. |
| Enrollment ConfigMap | Yes | Standard resource with optimistic locking and finalizers; needs explicit field protection and validation. |
| Dedicated host resource | Yes | Schema and status separation, at the cost of another API to install and maintain. |

Start with the enrollment ConfigMap proposal. Use the record UID to distinguish
enrollments and its `resourceVersion` for every conditional write. Persist the
check and grant finalizer together before contacting Nebraska. Record the exact
request, Node UID and workload baseline before their corresponding side effects.
After a conflict, reread and reconcile; never mint a new operation ID merely
because the Node patch failed. Keep the scheduler's stale-write protection for
the new record type. A restart must preserve holds, deadlines, occupied slots
and any obligation to end a grant.

| Observation | Action |
|---|---|
| Same host and Node UID | Continue the recorded operation within its original deadlines. |
| Same host, new Node UID | Never replay the old request. Follow the existing rebuild rules, including accepting a matching post-reboot commit. |
| Different host, same Node name | Block further operations. Resolve the old host's grant and reboot outcome separately before replacement. |
| Node absent | Keep counting it. Apply the normal deadlines and hold an uncertain reboot. Absence is not retirement. |

Restrict provisioning and state writes with separate identities and admission
rules. Enforce immutable enrollment inputs and protect state, finalizers and
record deletion. A namespace administrator who can bypass these controls can
invalidate the inventory. If field ownership cannot be enforced reliably with
ConfigMaps, prefer a dedicated resource with a status subresource.

### Retirement and handoff

Request retirement explicitly while the record still exists. Stop new checks,
resolve outstanding Nebraska grants and late reports, and verify the host has
finished or can no longer act on an old request. A timeout alone is not that
proof. If the host is missing, require the provisioner to confirm permanent
removal. Remove only protections centerpivot owns. Allow record deletion only
after cleanup and release of the finalizer. Do not use a time-to-live to infer
that a host is gone.

To replace the orchestrator, pause new work, reconcile all records to idle,
resolve holds, and verify no grants, requests, displaced workloads or owned
protections remain. Check the Nodes as well as the records: a controller can
stop between a state write and a Node patch. Stop the old controller and revoke
its write access before granting the next one access. Pausing scheduling alone
does not stop reconciliation. The successor uses the existing host protocol;
it does not need the previous controller's private records. Do not transfer an
in-flight operation between orchestrators.

## Decisions to validate before implementation

1. Can the provisioner supply a complete inventory and stable machine IDs before
   first registration? If not, define a trusted initial binding and a way to
   account for expected but unbound hosts before opening the budget.
2. Can the admission rules enforce retirement, policy retention and state
   ownership without a new API? Test deletion during a check, a controller
   outage, and a lost response immediately after Nebraska grants an update.
3. How will the inventory owner declare a host unavailable for maintenance?
   Verify that overlapping maintenance cannot spend the same slot twice.
4. Can the policy owner render the Node admission policy's `allowedSources`
   from the same rollout configuration? Test adding and retiring an app while
   a previous grant still needs its original source.

Run the same update and failure scenarios in both modes. In independent mode
use a cluster without Machine or Site CRDs. Delete the first of two Nodes
after finalization with one slot available, restart the controller, and prove
the second worker stays available. Exercise same-host rebuild, name reuse by a
different host, late boot reports, failed grant cleanup and retirement. Finally
replace the controller between two successful updates without changing host
configuration or recreating either Node.
