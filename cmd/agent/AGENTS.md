# agent

The unbounded agent turns a Linux host into a Kubernetes worker node and keeps it running. `start` bootstraps the host
and its node stack. `daemon` then runs on the host: it registers the Machine, repaves the node stack when the Machine
asks (which is also when the isolation mode changes), and carries out MachineOperations such as node reboots, agent
upgrades and resets. `reset`, `preflight`, `agent-upgrade`, `exec` and `logs` cover the rest. The node stack runs on
the host (`none`), in an nspawn machine, or in a container. `docs/content/guides/agent.md` and
`docs/content/reference/agent/` cover usage.

## Layout

- `main.go` - the `unbounded-agent` binary. `internal/cmd` holds its commands and the table that wires each isolation
  mode's backend, daemon operator and bootstrap plan.
- `internal/daemon/` - the daemon: its controllers for the Machine, Node and MachineOperations, and the repave, reboot,
  upgrade, reset and isolation-change work they run.
- `internal/bootstrap/` reapplies the stages of an owned installation, `internal/installstate/` owns the installation
  ownership record, `internal/migrate/` moves a live node to another isolation mode, `internal/attest/` gets a
  bootstrap token by TPM attestation against metalman, and `internal/nspawnops/` assembles the nspawn backend.
- `agent-artifacts-builder/` - builds and publishes offline bootstrap bundles that air-gapped hosts install from.
  Releases ship it. Its default Kubernetes versions and rootfs images are in `kubernetes-versions.txt` and
  `rootfs-images.txt`.
- `pkg/agent/` - the agent's public library, which holds most of its logic. It has its own `AGENTS.md`.
- `hack/agent/` - the kind e2e harness, and scripts for QEMU and Azure GPU test VMs.

## Things to know

- `pkg/agent` is public because the AKS Flex Node agent imports it. Put code only the unbounded agent needs in
  `cmd/agent/internal/`.
- The agent also uses `internal/provision`, `internal/hostroot`, `internal/agentartifacts`, `internal/executil` and
  `internal/fsutil`. They stay in the root `internal/` because `pkg/agent` imports them and may not import `cmd/`.

## Building and testing

- `go test ./cmd/agent/... ./pkg/agent/...` runs the unit tests.
- `make unbounded-agent` builds the Linux binary after lint and tests.
- `make agent-artifacts-builder` builds the bundle builder after lint and tests, and
  `make agent-artifacts-builder-build` builds it without them.
- `hack/agent/e2e-kind/README.md` describes the kind e2e suites. The `agent-e2e-kind` workflow runs them on pull
  requests that change the agent.
