# Centerpivot on independently provisioned workers

**Proposal.** Keep Machines as inventory and durable update records. Allow a
cluster to supply rollout policies without installing Sites or running a
provisioning controller. Today the controller still reads Sites and lists
MachineOperations, including when installed from manifests directly.

## One record per host

Suppose two workers share a budget of one unavailable host. The first is
drained, then loses its Node. A scheduler counting only Nodes could restart
the second worker. Instead, the owner publishes one Machine per expected
host, including workers that have not joined. The Machine survives a worker
rebuild. The owner preserves other controllers' labels, annotations and
finalizers, and respects resource-version preconditions during retirement.

The existing Machine state annotation and grant finalizer protect update
progress and cleanup. A finalizer retains the record, not the physical host.
The provisioner remains responsible for retirement and for excluding other
disruptive maintenance. A temporary Node absence is not retirement.

| Observation | Action |
|---|---|
| Same host and Node UID | Continue the recorded operation within its authorization window. |
| Same host, new Node UID | Never replay the old request. A matching commit may still establish the reboot outcome. |
| Different host, same Node name | Resolve the old host's update before authorizing work on its replacement. |
| Node absent | Keep charging the original budget. Preserve the record for recovery. |

## Policy and enrollment

Use one administrator-owned policy ConfigMap for direct and operator-managed
installs. Each named policy supplies the Nebraska endpoint, trust configuration,
applications, tracks, availability budget and deadlines. Use the same defaults
and validation in both modes. Keep the protocol prefix an installation setting
shared by the controller, admission rules and independently configured hosts.

In direct mode an explicit Machine policy label enrolls a host and selects its
budget. The Node's networking labels do not determine the update policy. The
node-info DaemonSet needs a separate Node selector to reach the hosts that
publish identity and version. Require one Machine per Node. Count unavailable
hosts once, including absent workers. Block starts for incomplete inventory,
ambiguous mapping or invalid policy. Do not let relabeling release a slot or
discard an outstanding grant. Retain the original policy through recovery.

Choose integrations at installation. A direct deployment can omit Sites,
MachineConfigurations and MachineOperations, including their permissions.
If maintenance coordination is enabled and the API fails, stop new starts
rather than assuming no maintenance is under way.

For operator installations, migrate existing Site settings to equivalent
policies before reducing the Site to an enable switch. Preserve separate
budgets. The operator installs the shared controller and reports status;
it must not overwrite or delete the administrator's policies. Render source
restrictions from the same validated policy revision. Keep the original
sources and CA available for obligations that survive policy changes.

## Stopping and removing the controller

Graceful disable stops new starts. A durably recorded stage request identifies
an existing update that can finish, subject to its deadlines and safety checks.
Do not backfill its slot. An emergency stop or a hold on the affected app takes
precedence: prevent new disruptive actions, then observe and recover hosts
that may already have received a finalize. Holds and grant cleanup continue
to protect other policies during disablement.

Before uninstalling, check both Machines and Nodes: a controller can stop
between a state write and a Node patch. Resolve outstanding grants, requests,
late reboot uncertainty, finalizers, displaced workloads, retained slots and
owned scheduling protections. A settled diagnostic hold alone need not prevent
removal; preserve it on the Machine for re-enablement. Stop the old writer
before another orchestrator takes over. Do not transfer in-flight operations.

## Validation before rollout

Exercise both installation paths, including migration, rollback, policy edits,
lost patch replies and leader replacement. Test the two-worker outage above,
deletion during an outstanding grant, a real worker rebuild, reuse of a Node
name by a different host, and late boot reports. Test disabling during a large
scheduling pass and ensure a restart admits no additional work. Verify that
the provisioner preserves update metadata through a source refresh and waits
for finalizer removal before the Kubernetes record disappears.
