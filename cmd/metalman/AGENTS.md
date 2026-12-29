# metalman

Metalman joins bare-metal machines to a cluster. It serves DHCP, TFTP and HTTP for PXE boot, and it can drive a machine's
BMC over Redfish to reset it, set its boot device and mount boot media. `README.md` covers usage and concepts.

## Layout

- `main.go` - the `metalman` binary. Its subcommands live in `internal/commands`. The container runs `serve-pxe`.
- `internal/` - private packages: `netboot` (boot files and media), `dhcp`, `redfish`, `attestation` (TPM-based node
  attestation), `machineops` (runs the host MachineOperations metalman owns), and their helpers.
- `metalmantest/` - exports the `serve-pxe` command, so the operator's tests can check documented override flags.
- `images/metalman/` and `images/netboot/` - the metalman image and the netboot image it serves. Some netboot tests
  read templates from `images/netboot/assets/`.

## Things to know

- The operator runs one metalman Deployment per Site that enables `spec.components.metalman`.
- `METALMAN_LDFLAGS` in the root `Makefile` stamps the default netboot image and bootstrap artifacts reference into
  `internal/commands` by package path. Go ignores a wrong path silently, so after moving or renaming that package, run
  `make metalman-stamp-check`.

## Building and testing

- `go test ./cmd/metalman/...` runs the unit tests.
- `make metalman` builds the binary after lint and tests, and `make metalman-build` builds it without them.
- `make metalman-stamp-check` checks the stamps. CI runs it too.
- `make image-metalman-local` builds the image. The `smoke-metalman` workflow PXE-boots a VM against it.
