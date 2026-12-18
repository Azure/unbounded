# `certify` - Single-Node GPU Pre-Certification CLI

Single-binary CLI and TUI for **single-node GPU pre-certification** over local
or SSH sessions with zero Kubernetes dependencies. All suites, benchmark
profiles, and 26 verification scripts under `deploy/certification/suites/` are
embedded via `go:embed`.

*(Multi-node cross-host fabric qualification such as `gpu-fabric.yaml` requires
cluster orchestration and is intentionally rejected by `certify`.)*

## Prerequisites

- NVIDIA GPUs with host driver (`nvidia-smi`)
- One container runtime: `docker`, `podman`, `nerdctl`, or bare `containerd` (`ctr` + `nvidia-container-runtime`)
- For `gpu-extended` stage `r18-dcgm-telemetry`: a running DCGM exporter at `http://127.0.0.1:9400/metrics`

## Build

```bash
make certify-build
# Static Linux builds (Grace Blackwell ARM64 or x86_64):
GOOS=linux GOARCH=arm64 CGO_ENABLED=0 go build -trimpath -o bin/certify ./cmd/certify
GOOS=linux GOARCH=amd64 CGO_ENABLED=0 go build -trimpath -o bin/certify ./cmd/certify
```

## Quick Start

```bash
# Interactive TUI (over SSH, pass -t)
./certify

# Quick single-node health check (~1m; auto-detects GPU profile & count)
./certify run

# Sustained presoak (~10m; skips multi-hour thermal/burn soaks)
./certify run --suite gpu-extended

# Full qualification including 2h GPU burn + DCGM Level 4 (~3h; detached/CI with --no-tui)
./certify run --suite gpu-extended --profile gb200-single-tray --soak full --no-tui -o ./cert-run
```

Inspect detached or finished runs anytime:

```bash
./certify status ./cert-run   # compact scorecard (updates live while running)
./certify report ./cert-run   # full Markdown report grouped by AKS certification categories
```

## Suites & Hardware Profiles

| Suite | Presoak (default) | Full (`--soak full`) | Notes |
| --- | --- | --- | --- |
| `gpu-recurring` | 2 stages (~1m) | 2 stages (~1m) | Inventory, ECC, quick NCCL all-reduce |
| `gpu-burnin` | 5 stages (~8m) | 7 stages (~1.5h) | Adds DCGM Level 4 + 30m GEMM soak in `full` |
| `gpu-extended` | 18 stages (~10m) | 20 stages (~3h) | Adds 2h GPU burn + DCGM L4 in `full`; `--enable certification-storage` adds 5 storage/model stages |

View embedded benchmark configs (`h100`, `h200`, `b200`, `b300`, `gb200`,
`gb200-single-tray`, `gb300`) or pass a custom YAML file:

```bash
./certify profiles
./certify profiles show gb200-single-tray > my-site.yaml
./certify run --suite gpu-extended --profile ./my-site.yaml
```

## Safety Guard & Mirrors

- **Active-GPU preflight (fail-closed):** Queries `nvidia-smi` immediately before launching and aborts if any selected GPU has active compute processes (or if `nvidia-smi` fails) unless `--force` is passed. Target idle GPUs with `--gpu-devices 2,3`.
- **Private mirrors:** Rewrite image registries with `--registry myacr.azurecr.io/mirror` or override one runtime with `--runtime pytorch=<image@sha256:...>`.
