# kubectl-unbounded

The `kubectl unbounded` plugin: it installs the operator, sets up Sites, and manages Machines, Gantry, workload
overrides and net. `docs/content/reference/cli.md` documents the commands.

## Layout

- `main.go` - the binary.
- `internal/app/` - every command. `internal/app/assets/` holds the node bootstrap script and cloud-init, and the net
  manifests `site init` applies; they are embedded.
- Commands use net's `kubectlplugin` (`net`), the operator's `override`, `crds` and `legacyns` packages, and the
  operator manifests `deploy/unbounded-operator` embeds.

## Things to know

- Tests that read the embedded operator manifests fail at once, naming the `make *-manifests` targets to run, until
  those manifests are rendered. `make test` renders them first.

## Building and testing

- `go test ./cmd/kubectl-unbounded/...` runs the tests.
- `make kubectl-unbounded` builds the plugin after lint and tests, and `make kubectl-unbounded-build` builds it without
  them, after rendering the manifests it embeds.
- Releases build it with GoReleaser, and the release workflow renders its krew manifest from `hack/krew-manifest.yaml`.
