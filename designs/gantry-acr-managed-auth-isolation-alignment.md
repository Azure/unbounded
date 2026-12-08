# Managed ACR authentication and node isolation alignment

Status: implemented
Scope: the shared registry-auth contract, the operator's Gantry component, and the node agents' isolation backends

Sections 1-5 describe the starting state on main (the DaemonSet installer and its
misalignment with the three isolation modes). Section 6 is the target design that
is now implemented: the operator publishes the policy in one ConfigMap that every
node agent watches, the kubelet configuration and a fleet-spread, bounded restart
live in the agent's isolation backend, and each agent reports its state in labels
on its own Node. Section 7 records the relationship to the working patch
(PR #1201), which the implemented design supersedes.
North star: managed ACR authentication (`attach-acr --auth-mode aks-identity-binding`) must work on every isolation mode the agent supports, and the failure modes observed on air-gapped nspawn nodes must be diagnosed and bounded rather than flapping forever.

## 1. What is implemented today on main

Managed ACR authentication was introduced in `3b19476fc` (#1037) and is the feature behind
`kubectl unbounded gantry attach-acr --auth-mode aks-identity-binding`. It has two halves:

### 1.1 The Azure + Kubernetes control plane (works)

`attach-acr` creates, for the selected AKS cluster:

- a Gantry-owned user-assigned managed identity (UAMI) named `gantry-pull-<6hex>`,
- an AKS identity binding for that UAMI,
- a cross-subscription `AcrPull` role assignment on the ACR scope,
- the `node-auth.yaml` policy in the `gantry-config` ConfigMap, switched to
  `mode: aks-identity-binding`, and the upstream registry in `config.yaml`.

The operator's Gantry component then reconciles the Kubernetes-side objects the kubelet token audience needs: the `gantry-acr-auth`
ServiceAccount, Role, RoleBinding, and the ServiceAccount-token audience. This half is
topology-independent and is not the subject of this document.

### 1.2 The node-side installer (the part that does not align)

The operator creates a DaemonSet `gantry-acr-auth` (one pod per Flex node). Each pod runs
`unbounded-operator registry-auth-node`, the node-side installer. The pod spec is:

- `HostPID: true`, `HostNetwork: true`,
- host `/` bind-mounted at `/host` (the pod's "node root"),
- `Capabilities.Add: [SYS_CHROOT]`, running as root.

The installer's model of the node is hard-coded in `internal/registryauth`:

- unit path: `<root>/etc/systemd/system/kubelet.service`,
- detection: scan `<root>/proc/*/comm == kubelet` and read `cmdline`,
- restart: `chroot <root> /usr/bin/systemctl restart kubelet.service`,
- the kubelet unit must contain `$KUBELET_NODE_CONFIG_ARGS` and must not already use an
  external credential provider.

So the installer is a k8s pod that reaches into the host, assumes the kubelet is a plain
`kubelet.service` unit visible in the host `/proc`, and restarts it with `chroot systemctl`.
That model is correct for a stock AKS VMSS node, and it is **none of the three isolation
modes** the agent actually runs Flex nodes with.

## 2. The three isolation modes, and where the kubelet lives in each

The agent's isolation backend names the modes:

| Mode | Constant | Where the node stack (kubelet) runs | Kubelet unit | How the agent reaches it |
|------|----------|-------------------------------------|--------------|--------------------------|
| nspawn | `isolation.ModeNSpawn` | a systemd-nspawn machine at `/var/lib/machines/<slot>` | `kubelet.service` *inside the machine* | `systemd-run --machine=<slot>` / `machinectl` |
| none | `isolation.ModeNone` | the host, as agent-owned systemd units | `unbounded-kubelet.service` (agent-owned name) | `systemctl` on the host |
| container | `isolation.ModeContainer` (experimental) | a privileged OCI container supervised by an agent unit | `kubelet.service` *inside the container* | `<runtime> exec <container>` |

The agent already abstracts all three behind one seam, the `isolation.Backend`
interface:

```go
type Backend interface {
    Mode() Mode
    Prepare(ctx context.Context, n NodeSpec) (NodeRoot, error)
    Start(ctx context.Context, r SlotRef) error
    Stop(ctx context.Context, r SlotRef) error
    Restart(ctx context.Context, r SlotRef) error
    Destroy(ctx context.Context, r SlotRef) error
    Status(ctx context.Context, r SlotRef) (Status, error)
    Exec(ctx context.Context, r SlotRef, cmd ExecSpec) (ExecResult, error)
    Logs(ctx context.Context, r SlotRef, opts LogOptions) (io.ReadCloser, error)
}
```

Every method the installer needs to operate a kubelet correctly, regardless of mode, already
exists on this interface: `Restart` (never touches the host, per its doc comment), `Status`,
`Exec` (run a command in the node stack), `Logs`, and `Mode`. The agent wires each mode's
backend in one composition table.

### 2.1 Why the installer's model matches none of the modes

- **nspawn:** the kubelet is at
  `/var/lib/machines/<slot>/etc/systemd/system/kubelet.service`, in the machine's own PID
  namespace. The installer's `<root>/etc/systemd/system/kubelet.service` (with
  `<root> = /host`) is the *host* path, which has no such unit, so the unit it edits (or
  refuses to find) is not the machine's unit. Its `chroot /host systemctl restart
  kubelet.service` reaches the host's systemd, not the machine's.

  Its `/host/proc` scan, however, is **not** categorically blind to the in-machine kubelet:
  a PID namespace is nested, so an ancestor namespace can see the descendants in it, and the
  machine's kubelet does appear in the host's `/proc`. The observed failure is therefore not
  "the scan can never see the in-machine kubelet" but an *observed verification failure*: on
  the reported nodes the installer issued a restart but never confirmed the managed flags
  took effect, and kept restarting on every tick. Two confounds make the diagnosis
  uncertain rather than certain, and both are named here instead of asserted:

  1. the installer pod runs with `HostPID: true` and a host `/` bind mount; the `/proc` it
     actually sees is whichever PID namespace it shares with the runtime that scheduled it.
     On an nspawn node that namespace may be the nspawn runtime's view rather than the
     physical agent host's, so which PIDs the scan enumerates depends on that namespace
     (a hypothesis to confirm per node, not a fact established by the report); and
  2. even when the in-machine kubelet's `/proc` entry is visible, the installer matches on
     `comm == kubelet` and reads a `cmdline` that is the machine's, but it restarts through
     the host unit, so a visible process does not prove the restart reached the right
     systemd.

  The honest statement is the observed one: the installer restarted a kubelet it could not
  verify, and the diagnostics it logs (the `/proc` enumeration and the unit path it tried)
  are the evidence for which confound applies on a given node. Section 3.1 restates this as
  an observed verification failure with the diagnostics to disambiguate it.
- **none:** the kubelet is `unbounded-kubelet.service` on the host. The installer looks for
  `kubelet.service` (the distro name), which is not the agent-owned unit. The agent's own
  code maps the user-facing name to the agent unit, confirming the two names are
  distinct.
- **container:** the kubelet is inside a container reached via `<runtime> exec`. The
  installer has no container-runtime path at all.

A stock VMSS node (host `kubelet.service`, visible in host `/proc`, restartable via
`chroot systemctl`) is the only topology the installer actually matches, and it is not the
topology the DaemonSet is scheduled for (`nodeSelector: kubernetes.io/os=linux` plus the
Flex node label).

## 3. What Marcello's report shows, and where the diagnosis landed

The first end-to-end run of managed mode on on-prem, air-gapped nspawn nodes is
[Azure/AKSFlexNode#249](https://github.com/Azure/AKSFlexNode/issues/249). Environment:
unbounded v0.26.0, AKS 1.37.0 (private), AKS Flex Node v0.3.0 with nspawn workers and
offline bootstrap, 4 on-prem Flex nodes, ACR in another subscription of the same tenant.

What worked:
- the UAMI, identity binding, and cross-subscription `AcrPull` grant were created;
- on 2 of the 4 nodes the installer configured the kubelet (the managed flags were present)
  and the node became Ready.

What did not:
- on the other 2 nodes the `gantry-acr-auth` pod stays NotReady with
  `reason="no running kubelet found; waiting before configuring node authentication"`, while
  the kubelet **is** reconfigured and then restarted every 30 s with no backoff
  (~56 restarts in 28 minutes).

The three asks:
1. reliable kubelet detection for nspawn-based Flex nodes, or logging that shows how
   detection fails;
2. backoff / retry cap instead of an unbounded kubelet restart loop, with a failure
   condition on the Site;
3. a supported, documented way to disable managed mode and clean up the node configuration.

### 3.1 The mechanism, restated as an observed verification failure

On the failing nspawn nodes the installer can issue a restart (the log shows the kubelet
stopping and starting) but can never confirm the managed flags took effect, so it restarts
on every 30 s tick forever. This is an *observed verification failure*, not a proven
topological fact: the report shows the restart loop, but it does not by itself prove which
of the section-2.1 confounds (the installer's namespace view of `/proc`, or restarting the
host unit rather than the machine's) is the one that applies on those nodes. The two are
distinguished by the diagnostics the installer should log and the ones the target design
makes unneeded:

- the list of PIDs the installer actually enumerated from its `/proc` (which namespace it
  was in, and whether the in-machine kubelet's PID was among them),
- the unit path it read and edited (the host `kubelet.service`, which on an nspawn node is
  not the machine's unit),
- the restart command it ran and through which systemd it ran it (the host `systemctl`, not
  the machine's), and
- the `cmdline` of the kubelet it *believed* it had verified, if any.

With those four, a node's failure is attributed to a named cause instead of a guess.

An earlier diagnosis (in the issue filed for this work) claimed the failing nodes were
"almost certainly none mode (host kubelet)" and that a pure-nspawn node "never takes
ownership and fails with no restart." That is contradicted by the report: the kubelet *is*
restarted on the failing nodes. The correct statement is the one in section 2.1: the
installer's host-`kubelet.service`-plus-`chroot`-systemctl model is not any Flex isolation
mode, and on nspawn nodes in particular it restarts through the host's systemd a unit that
is not the machine's. The `/proc`-blindness claim in the earlier text is retracted in favor
of the observed, diagnosable failure above; it is retained only as the *possible* confound
that the diagnostics exist to rule in or out.

## 4. What a follow-up patch changed, and what it still gets wrong

The working patch (branch `fix/gantry-acr-nspawn-detection-detach`, PR #1201) addresses the
asks as follows:

- ask 2 (backoff / retry cap / failure condition): kubelet restarts are now gated by a
  per-policy-revision budget of 3 with exponential backoff (2m, 4m, ... capped at 30m),
  persisted on the node at `/opt/unbounded/registry-auth/.restart-backoff` and keyed by the
  policy revision. The attempt is charged before the disruptive command runs, in both the
  managed and teardown paths. On exhaustion the installer reports
  `ErrRestartBudgetExhausted`. The operator surfaces a distinct `GantryReady` reason
  (`RegistryAuthFailed`). This directly answers ask 2 and the backoff half of ask 1.
- ask 3 (supported disable): a new `kubectl unbounded gantry detach-acr` command reverts
  `node-auth.yaml` to `mode: external`, waits for the operator to converge the external
  policy, removes the Gantry-owned Kubernetes grants, and retains the Azure identity /
  binding / `AcrPull` grant by default (`--remove-azure` deletes them, with ownership and
  cluster/kubeconfig validation). This answers ask 3.
- ask 1 (detection / logging): a one-shot node layout probe at startup, plus richer proc and
  unit diagnostics in the log.

The target implementation provides its own `kubectl unbounded gantry detach-acr` that
reverts `node-auth.yaml` to `mode: external`; the operator then publishes the external
policy and the agent removes the managed credential provider, so the supported-disable
path is the same policy used by `attach-acr` rather than a separate DaemonSet teardown.
`attach-acr` likewise converges by reading the node-reported registry-auth labels instead
of polling the installer DaemonSet.

The part that still gets ask 1 wrong is the probe's *claim*. It tests for the absence of a
host `kubelet.service` unit and labels that "the nspawn case," returning
`ErrUnsupportedKubeletLayout`. But Marcello's failing nodes *have* a reachable kubelet that
the installer can restart; the host unit being present or absent is not the condition that
distinguishes his failure from a working node. The probe therefore does not actually detect
the nspawn failure shape, and its docs/issue text overstate what it proves. The genuine
detection fix for ask 1 is mode-aware (below), and until that lands the probe should be
described honestly as "detects the topology the installer cannot reach" rather than "the
nspawn case."

## 5. The north star and why the current architecture cannot reach it

The north star is: **managed ACR authentication works on every isolation mode** the agent
supports, and the failures are diagnosed and bounded.

The current architecture cannot reach that north star for a structural reason: the
installer is a k8s DaemonSet that performs node-level kubelet mutation through a hard-coded,
topology-blind model. The correct operator of a kubelet, in every isolation mode, is the
agent's `isolation.Backend`, which already runs on the node, already knows the mode, and
already has `Restart` / `Status` / `Exec` / `Logs` / `Mode`.

A k8s DaemonSet is the wrong place for node-level configuration in general, and it is
strictly worse here because the agent already has the right abstraction sitting unused.
The two are also misaligned in control: the DaemonSet's readiness is a pod-level `/readyz`
signal that does not reflect whether the kubelet (the actual target) was configured, while
the agent's `Backend.Status` does reflect the node stack it operates.

## 6. Target design

Move the registry-auth kubelet configuration from the DaemonSet installer into the agent's
isolation backend, and shrink the operator's role to policy and state.

### 6.1 Ownership split

- **Agent (node-side):** owns "configure the kubelet to use the managed credential
  provider, verify it, and report state," done through `isolation.Backend` so all three
  modes work by construction. The node agent already knows the mode; it adds a
  registry-auth goal state driven by the policy. Two agents run Flex nodes: `cmd/agent`
  on Unbounded agent nodes, and the separate AKS Flex Node agent on AKS Flex workers,
  which is built on the public agent SDK and cannot import `cmd/agent` internals. The
  reconciler therefore lives in the public `pkg/agent/registryauth` package, whose `Run`
  each host agent starts with its node name. It runs its own controller manager, whose
  cache holds only the policy ConfigMap and the agent's own Node, so missing RBAC or a
  missing API on an older control plane cannot stop the host agent's manager. Neither
  agent needs an Unbounded `Machine`.
- **Operator (control plane):** owns "publish the policy (the `node-auth.yaml` content) to
  the nodes, and read back the node-reported state." It no longer creates a DaemonSet that
  restarts kubelets.
- **CLI:** `attach-acr` / `detach-acr` unchanged in user-facing shape; they still set the
  policy and the Azure-side objects.

### 6.2 Concretely

- The agent gains a registry-auth reconciler (a dedicated controller over the published
  policy) that, per active node slot:
  - reads the policy from `ConfigMap/unbounded-system/gantry-node-auth` (key
    `policy.json`), which only the operator writes. A missing ConfigMap is the external
    policy. Daemon credentials may get, and list or watch by name, only that ConfigMap,
    through a Role and RoleBinding the machina manifests grant. The agent reports the
    policy ID the operator published with it rather than computing its own, so an agent
    built against an older policy type still reports the operator's ID; it rejects a
    publication with fields it does not know, reporting it `Failed` with reason
    `PolicyUnreadable`, rather than apply a policy it only partly understands,
  - applies a managed policy only on a Node matching the policy's node selector, the
    Linux AKS Flex nodes that the operator grants the token audience to and counts. Any
    other node, such as one machina provisioned without the Flex label, runs the external
    policy, which also undoes a managed provider it no longer qualifies for,
  - downloads the stock ACR credential-provider binary into the node stack
    (`/opt/unbounded/registry-auth/bin`, pinned per-arch SHA256, like the other node
    binaries; it is a large upstream artifact, so it is not embedded in the agent). A
    binary already in place is kept only when it has the pinned hash, and a download
    replaces it only after its hash matches, so a partial download or a change to the
    pinned release is repaired. A download source or offline bundle pinned to another
    release is refused, and the bundle builder rejects it. The
    download honors the node's configured source, including an offline artifact mirror
    (`DownloadOverrides.ACRProvider`), because the provider is no longer supplied by an
    installer image and air-gapped nspawn nodes are the motivating environment. The
    offline bundle is resolved **lazily**, only when the provider binary is actually
    missing and a download is needed: a node in steady state (provider already in place)
    or converging to an external policy does not require the bootstrap source to remain
    available, so verification and teardown do not couple to it;
  - writes the credential-provider and azure config generated from the policy into the
    node stack through the mode-aware node root (so the path is correct per mode: machine
    rootfs for nspawn, the host for none, container rootfs for container). The node stack
    can create links in its own filesystem, so every read, write and removal resolves its
    path inside the host directory the root maps it to (`openat2` with
    `RESOLVE_IN_ROOT`), and the shared token proxy CA path refuses links altogether,
  - checks, before writing the provider flags, that the kubelet can run them: the Node
    must report a kubelet of at least 1.34, and the kubelet must not disable
    `KubeletServiceAccountTokenForCredentialProviders` in its `--config` file, its
    `--config-dir` drop-ins, or `--feature-gates`. A kubelet that cannot run the provider
    config would exit at startup, so the node reports `Failed` with reason
    `KubeletUnsupported` and keeps the provider off,
  - toggles the managed image credential provider flags in the kubelet's **existing**
    node-config drop-in (`$KUBELET_NODE_CONFIG_ARGS`, the same place the supported
    `Kubelet.ImageCredentialProvider` configuration lands) rather than a separate
    ExecStart-restating drop-in: it re-renders the drop-in from the template and node
    values provisioning uses, with the two provider flags on for a managed policy and off
    for the external one, so every other flag provisioning sets, such as the node name,
    node IP, labels, taints and configuration directory, is rendered exactly as
    provisioning renders it. It rewrites the drop-in only when the provider flags must
    change, and refuses a managed policy while the agent configuration declares another
    provider, so a customer provider is never overridden,
  - removes the kubelet drop-in the retired per-node installer wrote, which forces the
    provider flags, together with its markers, when the installer's owner record shows it
    wrote them, and restarts the kubelet without it,
  - daemon-reloads the mode's systemd manager (mode-correct) and verifies the reload
    succeeded before the disruptive restart, then restarts only the kubelet unit
    (mode-correct unit name: `unbounded-kubelet.service` for `none`, `kubelet.service` for
    `nspawn`/`container`), within a bounded, persisted budget charged before the
    disruptive restart. The first restart for a new policy waits for the node's turn in
    the publication's restart window (section 6.4), so the fleet does not restart every
    kubelet at once. The turn comes from the operator's clock, so the wait is also bounded
    by the same offset from when the node first saw the policy. After the restart the
    kubelet must keep running with the same process; a kubelet that exits instead has the
    provider flags rolled back and is restarted without them, so a configuration it
    rejects never leaves the node NotReady. A spent budget keeps the provider off until
    the policy changes. Before the budget is checked, a kubelet started since the last
    charged restart that runs the policy counts as converged, and a kubelet that is not
    running has the provider rolled back,
  - tracks the pending restart work durably (independent of the on-disk bytes) so a pass
    that wrote the files then crashed, or a restart that failed, still retries on the next
    pass, and clears it only when the kubelet is verified running the expected flags. Only
    what the kubelet reads at startup, the credential-provider config and the drop-in,
    owes a restart, and only once everything that can fail without changing them, such as
    the download, has succeeded. The provider reads the binary, `azure.json` and the token
    proxy CA on each pull, so rotating the CA restarts no kubelet. The records of a slot
    that is not active are dropped, since that slot is reprovisioned before it runs again,
  - verifies the flags by resolving the unit's MainPID in the node's namespace, reading
    that process's `/proc/<pid>/cmdline`, and checking the exact argv tokens (a missing
    MainPID or unreadable cmdline is an unknown state reported as a failure, not as
    proven cleanup; for an external policy a running kubelet with no managed tokens is the
    proven-external state), and
  - reports its state in labels on its own Node: `registry-auth.unbounded-cloud.io/policy`
    names the policy by ID (`external`, or the first 16 hex digits of the policy's
    SHA-256) and `registry-auth.unbounded-cloud.io/state` is `Configured` once the flags
    are verified, `Pending` while it retries, or `Failed` once the restart budget is
    spent, with the reason in the `registry-auth.unbounded-cloud.io/message` annotation.
    Carrying the policy ID lets the operator and CLI tell a report for the current policy
    from a stale one. The agent writes only on change, and removes the labels once the
    external policy is verified, so a node that never ran the managed provider carries
    none.
- Each pass runs under the host agent's lifecycle lock (`registryauth.Options.Lock`), so it
  never overlaps a repave, NodeReboot, AgentReset or upgrade of the same node.
  `unbounded-agent` takes installation ownership, the flock its lifecycle work, bootstrap
  and reset already take; the AKS Flex agent takes an in-process lock that its gated repave
  and MachineOperation reconcilers take. Lifecycle work that finds the lock held requeues
  after 2 seconds instead of blocking its serialized queue. A pass waits up to 30 seconds
  for the lock, retries 15 seconds later if it is still held, and is bounded to 15 minutes,
  so it cannot hold the lock indefinitely. Host agents also report node-stack changes
  (`registryauth.Options.Changes`), which start a pass as soon as the lock is free (see
  "Repave and reboot" in section 8).
- The `Backend.Restart` contract ("restart the node stack only, never the host") is exactly
  the safety property the installer's `chroot systemctl restart kubelet` was approximating
  and getting wrong on nspawn.
- The restart budget/backoff from the working patch is retained, but it bounds the *agent's*
  restarts, which are now mode-correct, and its persisted state lives where the agent keeps
  node state rather than in a DaemonSet's bind mount.
- The `gantry-acr-auth` DaemonSet is retired. The operator deletes the installer's
  DaemonSet, ServiceAccount, RoleBinding, Role, restart Lease and ConfigMap marker, in that
  order and each only when it owns it, and stops reading them once none is left. It keeps
  reconciling the ServiceAccount-token audience (topology-independent) and changes from
  "ensure a DaemonSet exists" to "publish the policy and read back the node labels."

### 6.3 Why this satisfies the north star

- **All isolation modes:** each mode's backend already knows where its kubelet is and how to
  reach it, so "configure the kubelet" is the same code path in all three modes, with no
  special-casing of nspawn.
- **Marcello's asks:**
  - ask 1 (detection / logging): the agent reads the kubelet's real state through
    `Backend`/`Backend.Status`, so detection is correct per mode, and `Backend.Logs` gives
    the exact failure diagnostics instead of a blind host-`/proc` scan.
  - ask 2 (backoff / failure condition): retained and now bounded against a mode-correct
    restart; the operator's `RegistryAuthFailed` condition reads back node-reported state
    instead of a pod-level signal.
  - ask 3 (supported disable): `detach-acr` sets the policy to external; the agent's
    reconciler removes the flags and reports convergence, with the same ownership-aware
    cleanup the patch already implements.

### 6.4 Control-plane scaling at 10k nodes

The design must not add per-node watches or excessive control-plane calls. It does not,
because it reuses the status path the agent already runs and removes the per-node DaemonSet
the current design adds.

What the current design does at scale:

- One DaemonSet whose spec the operator reconciles (topology-independent, one object).
- The kubelet-scheduling machinery that places and monitors **one installer pod per node**
  (10k pods at 10k nodes), each with a readiness probe firing every 5 s. The operator's
  `RegistryAuthFailed` signal is an aggregate of those pod statuses.
- The Azure/K8s audience RBAC, which is topology-independent.

What the target design does at scale:

- The installer DaemonSet is retired, so the 10k per-node pods and their probes are gone.
- **Delivery:** the operator publishes the policy in one ConfigMap,
  `unbounded-system/gantry-node-auth`, and each node agent watches that one object with a
  namespace and `metadata.name` field selector, the same kind of per-node ConfigMap watch
  the kubelet already holds for every ConfigMap a pod on the node mounts. The operator
  writes the ConfigMap only when the policy's ID changes. Nodes read a missing ConfigMap
  as the external policy, so an installation that never enables managed authentication
  publishes nothing.
- **Restart spread:** the publication carries `publishedAt` and a restart window of 60 ms
  per node, capped at 10 minutes, which 10k nodes reach. Each node takes its first kubelet
  restart for a new policy at a stable, hashed offset into the window, so the fleet
  restarts about 17 kubelets per second instead of all at once. A node that joins after
  the window restarts at once.
- **Reporting:** each agent patches the two labels and the message annotation on its own
  Node only when they change, usually once per policy change. NodeRestriction confines
  each agent to its own Node. A label patch is a Node update that every Node watcher sees;
  during a 10-minute rollout at 10k nodes that is about 17 per second, below the
  kubelets' own default status updates (one per node every 5 minutes, about 33 per
  second), and none at steady state.
- **Readiness:** the operator watches Node metadata only, through a cache already
  restricted to Linux AKS Flex nodes, and re-plans when a node joins, leaves, or changes
  its registry-auth labels or message. A join or leave re-plans at once; label and
  message changes wait 10 seconds and share one pass, so a 10k-node rollout runs about
  one pass every 10 seconds rather than one per report. Heartbeats and other updates do
  not enqueue the fleet pass. Readiness is computed from the cached labels, with no API
  calls.
- **CLI wait:** `attach-acr` and `detach-acr` check every 5 seconds with label selectors
  and a limit of 1, one selector for failed nodes and two for converging ones, instead of
  listing every Node. Each query returns at most one Node per page and follows continue
  tokens until it finds one, so a check usually sends three requests and returns at most
  a few Nodes whatever the fleet size. The wait allows the remaining restart window on top
  of `--timeout`.

Cost of one policy change at 10k nodes, against the `Machine`-based delivery this design
replaced before release:

| | `Machine` delivery | ConfigMap and Node labels |
|---|---|---|
| Operator writes to deliver the policy | about 10k `Machine` patches | 1 ConfigMap write |
| Agent writes to report | `Machine` status updates | 1-2 label patches per node |
| Writes for nodes that never run the managed provider | a registered `Machine` and its condition | none |
| Operator reads per pass | every `Machine` and Flex Node | cached Node metadata |
| CLI reads per check | every Flex Node and every `Machine`, every 2 s | 3 selector queries of 1 Node, every 5 s |
| Kubelet restarts | all at once | spread over up to 10 minutes |

Delivery through `Machine` also needed every AKS Flex worker to register a `Machine` named
after its node, which would conflict with the resource provider publishing `Machine`
objects for those workers: two `Machine` objects for one worker, a create race between
them, and an admission policy keyed on the `Machine` name. The node agents need only the
policy and their own Node, so this design uses neither.

## 7. Relationship to the working patch

The working patch (PR #1201) was a bounded, safe improvement to the *previous*
DaemonSet-installer architecture: it stopped the unbounded restart loop (ask 2), added the
supported disable (ask 3), and made the installer fail closed and diagnosable rather than
flap. That patch is now superseded: the target design in section 6 (published to the agents
in one ConfigMap, applied through the agent's isolation backend, and read back from Node
labels) is the architecture that is implemented, and it removes the
DaemonSet-does-node-work anti-pattern entirely. PR #1201's probe "nspawn" claim is
corrected in section 4, and its fixes (bounded restart, fail-closed verification,
detach) are re-expressed in the agent-backed reconciler rather than carried in the
installer.

## 8. Constraints and open questions

Constraints:

- **Scale:** clusters can have up to 10k nodes. The design must not add excessive
  control-plane calls for a status check. Section 6.4 shows the target design satisfies
  this: it removes the per-node installer DaemonSet, delivers the policy with one write
  that each agent receives on a single-object watch, spreads the kubelet restarts, and
  reads state back from Node labels with cached and selector-limited reads rather than a
  polling loop over nodes.

Open questions (resolved in the implementation):

- **Reconciler shape:** implemented as a dedicated, separate controller over the published
  policy (its own watch of the policy ConfigMap, a pass whenever the host agent reports a
  node-stack change, and a bounded 5m periodic requeue), not folded into the serialized
  repave/machine-op setup path, and serialized with that path by the host agent's lifecycle
  lock (section 6.2). It re-resolves the **mode-aware**
  node-stack root for the active slot (host for `none`, container rootfs for `container`,
  the machine directory for `nspawn`) so the provider files and the node-config drop-in land
  on the correct filesystem in every mode. The offline-artifact download override is
  resolved **lazily, only when the provider binary is actually missing** (so a steady-state
  or external-policy pass does not require the bootstrap source to remain available), and
  when resolved it wires `DownloadOverrides.ACRProvider` so the provider binary downloads
  from the offline mirror instead of the public upstream release.
- **Operator triggers:** the operator enqueues a registry-auth reconcile on a change to the
  policy source or the published policy, and on a Node becoming or stopping being an
  eligible Linux AKS Flex node or changing its registry-auth labels or message, not on
  status-only or unrelated Node updates. At 10k nodes a NodeReady heartbeat or unrelated
  label churn therefore does not fan out into a whole-fleet pass.
- **Aggregation shape:** `GantryReady` reports `RegistryAuthFailed` when any eligible node
  reports `Failed` for the current policy (the message carries the count and the first
  failing node), and `RegistryAuthInstalling` while nodes report another policy, retry, or
  have not reported. Under a managed policy a node without labels has not reported, which
  covers a node whose agent cannot apply the policy; under the external policy it has
  nothing to undo. It is computed from the operator's cached Node metadata, so it costs
  no API calls.
- **Namespace:** the node agents have no setting for the operator's namespace, so they read
  the policy from `unbounded-system`. With the operator in another namespace, a managed
  policy is reported as `RegistryAuthNamespace` instead of being published where no node
  reads it, and `attach-acr --auth-mode aks-identity-binding` refuses before any side
  effect.
- **Repave and reboot:** a repave, an isolation change or a NodeReboot renders the kubelet
  drop-in from the applied agent configuration, which does not carry the managed provider.
  The host agent reports the change once its lifecycle work ends (`unbounded-agent` after
  each repave reconcile and NodeReboot that held installation ownership, the AKS Flex agent
  after each worker start or restart), and the reconciler's pass runs as soon as the
  lifecycle lock is free. Before its one bounded kubelet restart, the pass withdraws a
  `Configured` report for the policy (writes `Pending`, "Reapplying: ..."), so the labels
  never report a kubelet that runs without the policy as configured. Private pulls fail
  between the rebuilt kubelet's start and that restart, typically seconds, and the kubelet
  retries them. Without the report, the gap would last until the next periodic pass, up to
  5 minutes. Folding the provider into the repave's desired configuration would instead
  register as drift, since the agent's drift check compares the kubelet's image
  credential provider, and repave every Unbounded agent node at once on a policy change.
- **Lock contention:** a pass holds installation ownership while it runs, including each
  periodic verification. A hand-run `unbounded-agent reset` or host `agent-upgrade` that
  lands during a pass fails at once with the error it already returns during any daemon
  lifecycle work ("another host lifecycle operation holds the installation lock"), and
  succeeds when retried.
- **Unit naming:** the restart and the node-config drop-in it edits use the mode-correct
  unit name (`unbounded-kubelet.service` for `none`, `kubelet.service` for
  `nspawn`/`container`), and the drop-in is edited in that unit's existing
  `20-node-config.conf` (where `$KUBELET_NODE_CONFIG_ARGS` lives), so the misalignment
  between the installer's hard-coded `kubelet.service` and the agent's units is gone by
  construction and the managed flags share the same effective-args path the supported
  `Kubelet.ImageCredentialProvider` configuration already uses.
- **Container mode:** `nspawn` and `container` share the in-machine kubelet and unit
  (`kubelet.service`), so they are both in scope behind the same isolation backend; `none` is
  the host-level path. The reconciler resolves the active slot's root, so it does not need a
  per-mode `ContainerIsolationEnabled` gate to reach the right filesystem.
