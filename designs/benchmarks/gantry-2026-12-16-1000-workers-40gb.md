# Gantry 40-GB benchmark

Run date: December 16, 2026 (EST), December 17, 2026 (UTC).

Completed: 2026-12-17T02:01:57Z

## Environment

- Cluster: `vapa-flex100`, Canada Central
- Workers: 1,000 `Standard_D8s_v3` (8 vCPUs, 32 GiB RAM, 512-GiB Premium SSD each), plus one system node
- Gantry / Unbounded: **v0.30.0**
- Runtime Gantry image on all 1,001 agents: `ghcr.io/azure/gantry@sha256:3664c1a940377ec0582dc37a8b5d1a9a7f1d0a41113ea744117b6ba7ce89e865`
- AKSFlex: **v0.5.0**
- Kubernetes: **v1.37.2**; containerd: **2.1.8**
- UI source: `f0705b32ec1fdf72e7d5f275bad120f2a42527c9`
- ACR managed authentication: `aks-identity-binding`
- Artifact streaming: disabled
- Concurrency settings: 16 coordinated origin pulls per agent; 10 peer serves per agent; containerd max concurrent downloads 6; 64 chairs, 8 seeds per layer

## Image and method

- Image: `vapagantry1k6ecc0114.azurecr.io/gantry-demo/generated@sha256:543cc42e41af9cb917bddcc71f4f1f2f5a323582cde2db07a25a57bc6669970d`
- Compressed layer bytes: **40005325874** (40.005 GB / 37.258 GiB), 41 layers
- Unmodified startup: `/bin/sh -c 'while :; do sleep 3600; done'`
- Created through Gantry UI API as `gantry-demo-fae87647627e5ec94eab`
- One pod per Flex worker; no manual image-pull secrets
- Pre-run payload cache: **0 / 1,001 agents** had payload bytes; **0** had all layers complete
- No cache pruning or workload deletion performed
- Collected a pre-run layer-cache and traffic baseline from all 1,001 Gantry agents, then sampled agent traffic and activity approximately every 30 seconds with at most 24 concurrent telemetry requests. Readiness percentiles use final Kubernetes Pod Ready transition timestamps, not the sampling interval.
- Nominal aggregate image size at 1,000 workers: 40.005 TB; this is a logical-size calculation, not measured network traffic

## Results

| Metric | Result |
|---|---:|
| Ready pods | 1,000 / 1,000 |
| Workload restarts | 0 |
| Gantry agent restart delta | 0 |
| Deployment created (UTC) | 2026-12-17T01:46:54Z |
| First pod Ready (UTC) | 2026-12-17T01:56:50Z |
| Last pod Ready (UTC) | 2026-12-17T02:00:37Z |
| All workers Ready from creation | 823.0 seconds |
| Readiness p50 / p95 / p99 | 675.0 / 732.0 / 775.0 seconds |
| Scheduled-to-Ready p50 / p95 | 674.0 / 730.0 seconds |
| Observed origin byte delta | 320.043 GB |
| Observed peer byte delta | 39725.298 GB |
| Sampled peak origin / peer rate | 3.580 / 180.288 GB/s |
| Largest sampled active origin / peer sum | 320 / 5662 |
| Failed agent telemetry requests across samples | 0 |

## Interpretation and limitations

- The [subsequent artifact-streaming run](gantry-2026-12-17-1000-workers-40gb-streaming.md)
  has different cache conditions and software configuration. The two records
  are not a controlled A/B comparison.
- **Recovered pull failures:** 419 distinct pods had image-pull warnings. Events recorded ACR `401 Unauthorized` errors on 411 pods and Gantry mirror `503 Service Unavailable` errors on 8 pods. These describe the observed errors, not a proven root cause. All pods recovered without changing credentials, restarting agents, or recreating the workload. This was not an error-free run.
- **Observed traffic mix:** 320,042,646,600 origin bytes and 39,725,297,927,302 peer bytes. Peers accounted for approximately 99.20% of their sum. This is a counter-based traffic share, not a measured cost saving or an A/B performance comparison.
- **Readiness:** all workers became Ready in 823 seconds (13 minutes 43 seconds); p50 was 675 seconds, p95 was 732 seconds, and p99 was 775 seconds.
- Single Gantry-enabled run, not an A/B comparison or proof of speedup.
- Readiness includes scheduling, pulling, unpacking and startup, not just network transfer.
- Traffic counters cover the whole cluster and can include unrelated activity. They are not image-specific billing measurements.
- Agent requests are staggered over each sampling window. Active sums are **not exact simultaneous concurrency peaks**. Rates are interval averages, not instantaneous peaks.
- Cache state was observed rather than reset. Containerd snapshot reuse was not independently inspected.
- Inspect counter-reset and agent-replacement flags in `summary.json` before interpreting byte deltas. Missing observations can undercount.
- Pods were checked with zero restarts for at least 60 seconds after all 1,000 became Ready. They remain running for inspection.

## Evidence

Raw evidence is retained locally in the ignored deployment workspace, not included in version control:

- [Machine-readable summary](../../tmp/gantry-benchmark-40gb/summary.json)
- [Compact sampled timeline](../../tmp/gantry-benchmark-40gb/timeline.json)
- [Pre-run per-agent cache and counter baseline](../../tmp/gantry-benchmark-40gb/baseline.json)
- [Sampled timeline and per-agent telemetry](../../tmp/gantry-benchmark-40gb/samples.jsonl)
- [Final per-pod timestamps and restarts](../../tmp/gantry-benchmark-40gb/pods-final.json)
- [Pull failure summary](../../tmp/gantry-benchmark-40gb/pull-error-summary.json)
- [Final Kubernetes events](../../tmp/gantry-benchmark-40gb/namespace-events-final.json)
- [Live Gantry configuration](../../tmp/gantry-benchmark-40gb/gantry-config.yaml)
- [Deployed Gantry image and configuration](../../tmp/gantry-benchmark-40gb/gantry-daemonset.json)
- [Provisioned component versions](../../tmp/gantry-benchmark-40gb/provisioned-versions.json)
- [OCI image startup configuration](../../tmp/gantry-benchmark-40gb/oci-config.json)
- [OCI image manifest and layer sizes](../../tmp/gantry-benchmark-40gb/oci-manifest.json)
