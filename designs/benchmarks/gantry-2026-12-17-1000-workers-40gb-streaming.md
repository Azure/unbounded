# Gantry artifact-streaming 40-GB benchmark

Run date: December 17, 2026 UTC. Deployment created at `04:10:54Z`.
Final traffic sample: `04:22:48.258559055Z`.

## Outcome

All **1,000 / 1,000** worker Pods became Ready in **67 seconds** with zero
workload restarts. Readiness p50 / p95 / p99 was **18 / 38 / 51 seconds**.
Existing workloads and Gantry infrastructure containers retained their
identities and restart counts throughout the benchmark.

This was **not an error-free or fully cold run**. There were recovered warning
events on 757 Pods, including private-origin range authorization failures and
mount I/O errors. The host-preparation fixes do not resolve the separate
private-origin authentication limitation described below.

## Environment and deployed fixes

- Cluster: `vapa-flex100`, Canada Central.
- Workers: 1,000 `Standard_D8s_v3`, each with 8 vCPUs, 32 GiB RAM, and a
  512-GiB Premium SSD; one additional system node.
- Kubernetes: v1.37.2; containerd: 2.1.8.
- Gantry agents and snapshotters: released v0.30.0 binaries.
- AKSFlex: `v0.5.0-pr514`, commit
  `9d8e318d463c85a82160d4d4ec7d3134105b3454`.
- Configurator source: Unbounded commit
  `146cd902d58dd0c9348abb7f1b983b72db8b2f50`.
- Configurator image:
  `vapagantry1k6ecc0114.azurecr.io/gantry-node-config@sha256:5e6f729ad0ba3421de4db3b846bb8be080d6b695080e91a343d8a9c44743e9d8`.
- ACR managed authentication remained enabled; no workload image-pull secrets
  were added.
- The operator remained v0.30.0. Supported workload overrides supplied the fixed
  configurator and `HostToContainer` propagation for snapshotter devices.

All 1,000 distinct worker `AgentUpgrade` operations completed. All 1,000 streaming
adapters were Ready before the benchmark. No provisioning-script NBD
preparation, node-container restart, host reboot, or VM restart was used.
The first 50 configurators were aligned to the final image in place, preserving
all snapshotter Pod UIDs, container IDs, and restart counts.

## Image, method, and cache conditions

- Original image:
  `gantry-demo/generated@sha256:543cc42e41af9cb917bddcc71f4f1f2f5a323582cde2db07a25a57bc6669970d`.
- Converted image:
  `vapagantry1k6ecc0114.azurecr.io/gantry-demo/generated@sha256:ebe37f3f75d0fe714740fd6dbecfb91339131b21a9e4a100e748b69cd2fef9be`.
- Converted layer bytes: **40,356,221,952**, 41 layers.
- Created through the existing Gantry UI API as
  `gantry-demo-e13c5682416791c139c7`, one Pod per Flex worker.
- Original default command preserved:
  `/bin/sh -c 'while :; do sleep 3600; done'`.
- Readiness uses final Kubernetes Ready-condition transition timestamps, not
  polling observation times.
- Sampled all 1,001 main Gantry agents, with at most 40 concurrent telemetry
  requests. Excluded snapshotter/configurator Pods from that agent roster.
- Continued collecting after startup until a complete sampling window reported
  zero active origin and peer layer transfers.
- Captured Gantry UI SSE events as well as Kubernetes and per-agent evidence.

Canary validation preceded this run. At the immutable pre-run baseline:

| Worker cache state for converted layers | Workers |
|---|---:|
| No available converted-layer bytes | 933 |
| Partially cached | 56 |
| All 41 layers complete | 11 |

Agents reported **735,490,853,376 available converted-layer bytes** in aggregate.
The system node had none. No caches were pruned and no existing workloads were
removed. Warm providers can serve otherwise cold consumers, so even the 933
empty consumers do not constitute an all-cold cluster experiment.

## Results

| Metric | Result |
|---|---:|
| Ready worker Pods | 1,000 / 1,000 |
| First / last Pod Ready (UTC) | 04:10:57 / 04:12:01 |
| Creation to first / all Ready | 3 / 67 seconds |
| Readiness p50 / p95 / p99 | 18 / 38 / 51 seconds |
| Scheduled-to-Ready p50 / p95 | 17 / 36 seconds |
| Benchmark workload restarts | 0 |
| Main Gantry agent restart delta / replacements | 0 / 0 |
| Changed configurator or snapshotter container identities/restart counts | 0 |
| Changed preexisting workload identities/restart counts | 0 |
| Changed Kubernetes node UIDs / boot IDs | 0 / 0 |
| Timed origin layer-byte delta | 86,507,520 bytes (86.508 MB) |
| Timed peer layer-byte delta | 39,717,150,360,664 bytes (39.717 TB) |
| Peer delta in sample collected after all-Ready observation | 1,818,645,999,192 bytes |
| Sampled peak origin / peer rate | 0.0042 / 100.097 GB/s |
| First zero-active-transfer sample after creation | 714 seconds |
| Fully cached workers in final sample | 1,000 / 1,000 |
| Converted-layer bytes available on workers in final sample | 40,356,221,952,000 |
| Counter-reset or agent-replacement flags | 0 |

Startup completed long before background cache filling. The final cache
inventory is not evidence that the sleeping application read all 40 GB.

### Recovered errors and remaining authentication limitation

Warning events affected **757 distinct Pods**. Categories overlap:

- 358 Pods had detailed image resolution/pull failures containing ACR
  `401 Unauthorized`, with corresponding pull/backoff warnings.
- 729 Pods had snapshotter range-read `status 401` warnings while opening
  OverlayBD metadata.
- 59 Pods had snapshotter mount `input/output error` warnings.

All 1,000 eventually became Ready without recreating the workload or restarting
its containers. Agent counters increased by 875 origin failures, 112 peer-busy
responses, and one peer-dial failure. These counters are not unique Pod counts.
The I/O errors were observed; they are not independently proven to have a
single cause.

With the configured direct private-ACR upstream, canonical-origin range
fallback does not receive the requester-delegated authorization used for OCI
pulls. The range origin client sends the range request without registry
authorization. This code is unchanged from released v0.30.0. Cache and peer
availability allowed this run to recover, but it does not prove that an
uncached private-origin range can be fetched successfully.

Cold-origin credential delegation required separate Gantry agent and operator
changes (implemented afterward on the same branch and validated live against a
cold uncached 1-GB private-ACR streaming image with zero warning events and
zero `source="origin",outcome="error"` range requests). The timed 40-GB
benchmark metrics above reflect the v0.30.0 Gantry agent run before that
authentication fix was deployed.

## Comparison and limitations

The [ordinary-image run](gantry-2026-12-16-1000-workers-40gb.md) reached all
1,000 Ready in 823 seconds, versus 67 seconds here. This is **not a controlled
A/B result or proof of a streaming-only speedup**: image representation, cache
state, provider warmness, and software configuration differ.

The timed 86.508-MB origin delta excludes canary preparation and warming.
Before this run, agent counters already totaled **324,421,226,861 origin bytes**
since those processes started, including activity outside the timed benchmark.
Those counters are not image-specific. The timed origin delta must not be
compared with the original cold run's origin bytes as an enablement cost saving.

Traffic counters cover cluster layer transfers and may include unrelated
activity. Samples are staggered; rates are interval averages, not simultaneous
global peaks. Readiness measures startup of the unchanged sleeping command,
not full application consumption of the payload.

Separately, three canaries each read 120 one-MiB samples across all 40 payload
files and matched the original image's hashes. An NBD-backed read-only ext4
mount was verified. These tests establish real filesystem reads, not a
full-image read on all workers or successful cold private-origin fallback.
Live isolation testing used nspawn; native isolation is covered by automated
tests only.

## Evidence

Raw evidence is retained locally in the ignored deployment workspace:

- [Machine-readable summary](../../tmp/gantry-streaming-benchmark-20261217/summary.json)
- [Pre-run per-agent cache and counters](../../tmp/gantry-streaming-benchmark-20261217/baseline.json)
- [Sampled traffic timeline](../../tmp/gantry-streaming-benchmark-20261217/samples.jsonl)
- [Final per-agent observations](../../tmp/gantry-streaming-benchmark-20261217/final.json)
- [Final Pod timestamps and restarts](../../tmp/gantry-streaming-benchmark-20261217/pods-final.json)
- [Final namespace events](../../tmp/gantry-streaming-benchmark-20261217/events-final.json)
- [Infrastructure container identity comparison](../../tmp/gantry-streaming-benchmark-20261217/infrastructure-container-differences.json)
- [Existing workload identity comparison](../../tmp/gantry-streaming-benchmark-20261217/existing-workload-differences.json)
- [Gantry UI SSE capture](../../tmp/gantry-streaming-benchmark-20261217/ui-events.sse)
