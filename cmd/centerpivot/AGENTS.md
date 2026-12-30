# centerpivot

centerpivot updates Azure Container Linux (ACL) nodes from Nebraska. Its design
is [`designs/centerpivot.md`](../../designs/centerpivot.md). This file covers how
the code is laid out, how to build and test it, and the rules for changing it.

## The boundary

`cmd/centerpivot` keeps its code to itself. Only two packages are exported,
because other components need them:

| Package | Exports | Imported by |
|---|---|---|
| `operatorapi` | How to read a held node from a Machine's state, and the update request sources the node admission policy allows | The operator's centerpivot component |
| `hostagent` | `ConfigureTridentACLAgent`, `RemoveTridentACLAgentConfig` | The host agent: its nspawn start and its reset |

Everything else is under `internal/`, which Go lets only `cmd/centerpivot`
import. When code outside needs something new, add it to one of these two
packages, as narrowly as you can, rather than exporting another package.

`hostagent` is linked into the agent binary, so keep it small. It decides
enrollment and delegates Trident configuration and cleanup to the shared agent
library. Only the three Trident protocol keys follow the configured annotation
prefix. Keep the controller and the Node admission policy in agreement.

The other components own what they write. The operator's centerpivot component
installs centerpivot and reports holds. The host agent binds the host's
`/etc/machine-id` into the node's nspawn machine on ACL hosts, and node-info
reads it at the agent's `goalstates.HostMachineIDPath`.

## Layout

| Path | What |
|---|---|
| `main.go` | The binary. |
| `internal/cmd` | The command line: `controller`, `node-info`, and `version`. |
| `internal/controller` | The scheduler that hands out update slots, and the node reconciler, which takes one step for one node per pass. |
| `internal/drain` | `kubectl drain`'s rules, a step at a time, and whether the workloads moved off a node have recovered. |
| `internal/omaha` | Nebraska's update check, and the reports of an update's end, failed or finished, all shaped like trident-acl-agent's own. |
| `internal/render` | Source-tree tool for independent installations. |
| `internal/rollout` | Policy decoding, validation, defaults and update budgets shared with installers. |
| `internal/identity` | The agent's Nebraska instance ID, os-release parsing, and the `agent-info` annotation. |
| `internal/nodeinfo` | The node-info DaemonSet, which publishes `agent-info` until Trident does. |
| `internal/contract` | trident-acl-agent's annotation contract: requests and statuses. |
| `internal/names` | The labels, taints, and annotations the parts agree on. |
| `operatorapi` | What the operator reads from centerpivot, and the tests of the rendered manifests against centerpivot's code: the admission policies against the requests centerpivot writes, and node-info's version key against the host agent's. |
| `hostagent` | Enrollment on worker start and cleanup on reset. |

Outside `cmd/centerpivot` are the parts that aren't Go code, or that aren't
centerpivot's alone:

1. `deploy/centerpivot`: the manifests and admission policies the operator
   component applies.
2. `images/centerpivot`: the image.
3. The Site's `centerPivot.enabled` installation switch and the generated CRD.
4. `cmd/unbounded-operator/internal/components/centerpivot`: the operator
   component.
5. In the host agent: the machine-ID bind (`pkg/agent/goalstates`), and the
   nspawn start that runs `ConfigureTridentACLAgent` (`cmd/agent/internal/nspawnops`).
6. Lists that name centerpivot: the operator's registry, the override
   allowlist, the release and nightly image lists and their coverage test, the
   release BOM, the Makefile, and `.goreleaser.yml`.

## Build and test

```bash
make centerpivot-manifests   # renders deploy/centerpivot; operatorapi's and the operator component's tests need it
go test ./cmd/centerpivot/... ./cmd/unbounded-operator/internal/components/centerpivot/...
make centerpivot-build       # bin/centerpivot
make image-centerpivot-local
```

`make test`, `make lint`, and `make generate` cover centerpivot with the rest of
the repository.

The end-to-end test runs centerpivot on real ACL nodes, with a real Nebraska,
`trident-acl-agent`, and Trident. It needs KVM, root Podman, and ACL images; its
[README](../../hack/acl-abupdate/README.md#centerpivots-end-to-end-test) says
how to set them up:

```bash
hack/acl-abupdate/centerpivot_e2e.py test
```

Run it after changing anything a node takes part in: the host agent's part,
the request and status contract, node-info, the drain, or the manifests and
admission policies. Its scenarios cover each update path on real nodes; cases
that need many nodes or apps belong in the controller's unit tests.

## Rules

1. The reconciler never blocks. Each pass takes one step for one node and asks
   to be called again; long waits are deadlines kept in the node's state.
2. A node's state lives in its Machine's `centerpivot.unbounded-cloud.io/state`
   annotation, written with the Machine's `resourceVersion`, so two leaders
   can't both act. While the state records a Nebraska grant, the Machine keeps
   the `centerpivot.unbounded-cloud.io/grant` finalizer, written in the same
   patch, so deleting the Machine doesn't lose the grant before it's ended.
   During deletion or a prefix mismatch, retain an existing finalizer while
   the Node still carries the update's request, even when the grant has ended.
3. Requests carry exactly the contract's fields, because trident-acl-agent
   refuses unknown ones. They're written as compact JSON, and the admission
   policy matches `"server":"..."` and `"appId":"..."` in that text, so change
   how requests are encoded only together with the policy.
4. Every update that stops without finishing ends its Nebraska grant: `idle()`
   and `held()` hand the update's grant to `EndGrant`, and the next pass
   reports it failed. New ways for an update to stop go through them.
5. Nebraska and the drain are behind the `Nebraska` and `Drainer` interfaces, so
   tests use fakes. The controller's tests have a harness that plays the node's
   agent.
6. Tests cover the core behavior, table-driven, with `t.Parallel()`.
