# azure-machine-ops-controller

The machine-ops controller for Azure virtual machines. It runs host operations on them and, with `--enable-capacity`,
creates and deletes virtual machines for `MachineAllocation` objects. `README.md` covers its layout, its scopes and how
to write a controller for another provider.

## Layout

- `main.go` - flags and the controller-runtime manager. It has no provider logic.
- `internal/azurevm/` - the Azure VM provider. It imports only the API types and `pkg/machineops`.
- `pkg/machineops/` - the SDK it builds on. See `pkg/machineops/AGENTS.md`.
- `deploy/machine-ops/` - manifests. The operator does not manage them: `make machine-ops-manifests` renders them.
- `images/azure-machine-ops-controller/` - the container image.

## Building and testing

- `go test ./cmd/azure-machine-ops-controller/...` runs the tests. `envtest_test.go` skips unless `KUBEBUILDER_ASSETS`
  points at envtest binaries.
- `make azure-machine-ops-controller` builds the binary after lint and tests, and
  `make azure-machine-ops-controller-build` builds it without them.
- `make image-azure-machine-ops-controller-local` builds the image.
