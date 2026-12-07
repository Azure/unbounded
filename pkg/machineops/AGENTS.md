# machineops

The public SDK for machine-ops provider controllers. A provider registers callbacks for host operations (reboot, power,
replace) and, optionally, for capacity (`MachineClass` and `MachineAllocation`), and the SDK runs the reconcilers.
`cmd/azure-machine-ops-controller` is the in-tree provider and the reference for writing one; its `README.md` documents
the provider contract.

## Layout

- This directory - the provider registration: `NewProvider`, the operation and capacity callbacks, and their types.
- `controller/` - adds the reconcilers to a controller-runtime manager (`AddToManager`, `AddCapacityToManager`).
- `controller/internal/reconcilers/` - the reconcilers. Go's `internal` rule limits it to `controller/`, its only user.

## Things to know

- Other repositories can import `pkg/machineops` and `pkg/machineops/controller`, so changing their exported API breaks
  those providers. Keep new code in `controller/internal/reconcilers` unless a provider needs it.
- The reconcilers build host replacement and allocation cloud-init with `internal/provision`, and resolve Machine
  configurations with `internal/machineconfigs`.

## Building and testing

- `go test ./pkg/machineops/...` runs the tests. The API-server tests in `controller/` skip unless `KUBEBUILDER_ASSETS`
  points at envtest binaries.
