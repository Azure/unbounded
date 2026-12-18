# GPU Certification Suites & Hardware Benchmark Profiles

Embedded declarative suites (`*.yaml`), hardware benchmark configs
(`profiles/*.yaml`), and verification scripts (`scripts/*.sh`) used by both
standalone single-node pre-certification (`cmd/certify`) and cluster workflows.

## Suite Selection Guide

| Suite | Scope | Typical Duration | Prerequisites | Purpose |
| --- | --- | --- | --- | --- |
| `gpu-recurring.yaml` | Single-node | ~1m | GPUs + container runtime *(optional Kueue queue in cluster mode)* | Quick GPU inventory, ECC check, and fast intra-node NCCL all-reduce. |
| `gpu-burnin.yaml` | Single-node | ~8m presoak / ~1.5h full | GPUs + container runtime *(optional `--enable certification-storage` for Nemotron-5 8B)* | NVCRE single-node burn-in: inventory, DCGM Level 4, 30m GEMM soak, and 16 GiB NCCL sweeps. |
| `gpu-extended.yaml` | Single-node | ~10m presoak / ~3h full | GPUs + node DCGM exporter (`r18`); `--enable certification-storage` for 5 storage/vLLM/training stages | Extended R01-R21 + readiness qualification: preflight, health/C2C, BF16/FP8 GEMM, determinism, nvbandwidth, NCCL, CPU STREAM, HBM, 2h burn, and DCGM L4. |
| `gpu-fabric.yaml` | Multi-node (2+ nodes) | ~15-30m | Certified peers + active IB/RoCE fabric (`/sys/class/infiniband`) + cluster rendezvous | Cross-node fabric link pre-check and multi-node NCCL all-reduce. |

## Hardware Benchmark Profiles (`profiles/*.yaml`)

Each supported SKU (`h100`, `h200`, `b200`, `b300`, `gb200`, `gb200-single-tray`,
`gb300`) declares expected GPU count, CPU/NUMA layout, NVLink & Grace C2C links,
backend transport defaults, and fail-closed numeric thresholds.

*(Note: Profiles using `ncclBackend.backend: Socket` with `socketInterface: lo`
exercise single-node loopback socket transport only; configure `IB` + active HCA
ports for InfiniBand/RoCE fabric testing.)*
