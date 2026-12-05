# gantry

Gantry distributes container images inside a cluster. An agent on each node is containerd's registry mirror: it
fetches content from peers and contacts the upstream registry only a small, fixed number of times per digest. When a
`ClusterCache` named `gantry` exists, the operator switches Gantry to its Racer backend instead.
`designs/gantry-detailed-design.md` describes the design, and `deploy/gantry/README.md` covers deployment.

## Layout

- `main.go` and the other files here - the `gantry` binary: the agent, `init`, the OverlayBD `snapshotter` and
  `version`.
- `gantry-node-config/` - the OverlayBD node configurator binary.
- `internal/` - private packages. `internal/proto/coord/v1` holds the peer coordination protocol: edit `coord.proto`,
  then run `make generate`.
- `gantrytest/` - an in-process Racer-mode mirror for other components' tests. racer-loadgen uses it; keep it small.
- `e2e/` - the kind-based end-to-end suite, built with `-tags e2e`. See its `README.md`.
- `hack/` - development tools:
  - `gantry-benchmark` is the benchmark tool, `acr-origin-proxy` is the origin proxy it deploys, and
    `gantry-benchmark-monitor` watches a run. Their scripts and `Makefile` are in `hack/gantry-benchmark/` at the
    repository root.
  - `gantry-chart-stage` stages the standalone Helm chart for `make gantry-chart-package`.
- `deploy/gantry/` - the Helm chart. The operator installs its operator profile once, when any Site leaves
  `spec.components.gantry.enabled` unset or `true`, and keeps reconciling it even after every Site opts out.
- `images/gantry/`, `images/gantry-node-config/` - the container images. `images/acr-origin-proxy/` builds the
  benchmark's origin proxy.

## Things to know

- The operator configures Gantry's Racer mode with `GANTRY_RACER_CACHE` and the socket mounts. Gantry does not
  hard-code the cache name.

## Building and testing

- `go test ./cmd/gantry/...` runs the unit tests.
- `make gantry` builds the binary after lint and tests, and `make gantry-build` builds it without them.
- `make gantry-manifests` renders the operator profile, and `make gantry-chart-lint` checks the standalone chart.
- `make e2e-gantry` runs the end-to-end suite on kind.
- `make image-gantry-local` and `make image-gantry-node-config-local` build the images.
