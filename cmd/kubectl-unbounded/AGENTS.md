# kubectl-unbounded

The `kubectl unbounded` plugin. `install` bootstraps the CRDs and the unbounded-operator. `site init` creates a Site
with its net resources. `machine` registers and manages Machines: their configurations, MachineOperations such as
reboots, repaves, agent upgrades and replacement, and manual bootstrap. `gantry attach-acr` configures Gantry's image
acceleration, `overrides` lists, checks and reports component workload overrides, and `net` inspects and manages the
network. `docs/content/reference/cli.md` documents the commands.

## Layout

- `main.go` - the `kubectl-unbounded` binary. It only calls `app.Run`.
- `internal/app/` - every command. `internal/app/assets/` holds the node bootstrap script and cloud-init, and the net
  manifests `site init` applies; they are embedded.
- Other components supply some commands and checks:
  - net's `kubectlplugin` package is the `net` subcommand.
  - The operator's `override` package parses and validates the documents `overrides` handles.
  - The operator's `crds` and `legacyns` packages tell `install` which CRDs to wait for and which namespaces to refuse.
  - `install` applies the rendered operator manifests that `deploy/unbounded-operator` embeds.

## Things to know

- `install` hashes the operator's settings ConfigMap the same way as the operator chart's `configHash` helper, so
  changing a setting rolls the operator either way. Change both together.
- Tests that read the embedded operator manifests fail at once, naming the `make *-manifests` targets to run, until
  those manifests are rendered. `make test` renders them first.

## Building and testing

- `go test ./cmd/kubectl-unbounded/...` runs the tests.
- `make kubectl-unbounded` builds the plugin after lint and tests, and `make kubectl-unbounded-build` builds it without
  them, after rendering the manifests it embeds.
- Releases build it with GoReleaser, and the release workflow renders its krew manifest from `hack/krew-manifest.yaml`.
