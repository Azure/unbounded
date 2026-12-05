# racer-loadgen

Load generator for Racer and Gantry. It serves deterministic synthetic blobs and reads them repeatedly through Gantry's
registry API, Racer's client Unix socket or racer-object's S3 endpoint, without keeping a local content cache.
`README.md` describes the workloads, backends and measurements.

## Layout

- This directory - all Go code, in `package main`.
- `performance/` - an opt-in measurement. `run.sh build` builds Racer, the Rust control program in `control.rs` and the
  test binary. `run.sh run` runs `TestRacerMixedPerformance` in a private mount namespace, which needs passwordless
  `sudo`.
- `deploy/racer-loadgen/` - kustomize manifests. The operator does not manage them.
- `images/racer-loadgen/` - the container image.

## Things to know

- `gantry_test.go` and `performance_test.go` run Gantry in-process through `cmd/gantry/gantrytest`, so changes to
  Gantry can break them.

## Building and testing

- `make racer-loadgen-test` runs the tests with the race detector.
- `make racer-loadgen` builds the binary after the tests, and `make racer-loadgen-build` builds it without them.
- `make image-racer-loadgen-local` builds the image.
- `bash cmd/racer-loadgen/performance/run.sh build`, then `run`, runs the performance measurement.
