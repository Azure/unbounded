#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

exec python3 - "$@" <<'PY'
import json, math, os, pathlib, re, shutil, signal, subprocess, sys, tempfile

results_dir = pathlib.Path(os.environ.get("CERTIFICATION_RESULTS_DIR") or "/results")
(results_dir / "artifacts").mkdir(parents=True, exist_ok=True)
collective = os.environ.get("CERTIFICATION_NCCL_COLLECTIVE") or "all-reduce"
min_bytes_raw = (os.environ.get("NCCL_MIN_BYTES") or "8").strip()
max_bytes_raw = (os.environ.get("NCCL_MAX_BYTES") or "16G").strip()
num_iters = (os.environ.get("NCCL_NUM_ITERATIONS") or "20").strip()
num_cycles = (os.environ.get("NCCL_NUM_CYCLES") or "2").strip()
participant_count_raw = (os.environ.get("CERTIFICATION_PARTICIPANT_COUNT") or "1").strip()
participant_index_raw = (os.environ.get("CERTIFICATION_PARTICIPANT_INDEX") or "0").strip()
master_addr = (os.environ.get("MASTER_ADDR") or "127.0.0.1").strip()
master_port = (os.environ.get("MASTER_PORT") or "29500").strip()
rdzv_id = f"{os.environ.get('CERTIFICATION_RUN_NAME') or 'signal'}-{os.environ.get('CERTIFICATION_STAGE_NAME') or collective}"

TORCH_NCCL_CODE = r"""
import json, math, os, pathlib, time, torch, torch.distributed as dist

def parse_bytes(raw):
    s = raw.strip().upper()
    for suf, mult in (("GIB", 1<<30), ("GB", 1<<30), ("G", 1<<30), ("MIB", 1<<20), ("MB", 1<<20), ("M", 1<<20), ("KIB", 1<<10), ("KB", 1<<10), ("K", 1<<10)):
        if s.endswith(suf):
            return int(float(s[:-len(suf)]) * mult)
    return int(s)

def main():
    rank, local_rank, world = int(os.environ["RANK"]), int(os.environ["LOCAL_RANK"]), int(os.environ["WORLD_SIZE"])
    coll = os.environ["SIGNAL_COLL"]
    min_b, max_b = max(parse_bytes(os.environ["SIGNAL_MIN_BYTES"]), 1024), parse_bytes(os.environ["SIGNAL_MAX_BYTES"])
    iters, cycles = int(os.environ["SIGNAL_ITERS"]), int(os.environ["SIGNAL_CYCLES"])
    torch.cuda.set_device(local_rank)
    dist.init_process_group(backend="nccl")
    try:
        dev = torch.device(f"cuda:{local_rank}")
        # Cap buffer size to <=25% of free GPU memory to avoid OOM on smaller GPUs.
        free_mem, _ = torch.cuda.mem_get_info(dev)
        max_b = min(max_b, max(1 << 20, free_mem // 4))
        sizes, sz = [], max(min_b, 1 << 10)
        while sz <= max_b:
            sizes.append(sz)
            sz *= 2
        if not sizes:
            sizes = [max_b]
        rows, wrong = [], 0
        for _ in range(cycles):
            for size_b in sizes:
                if coll in ("all-reduce", "loopback"):
                    n = max(1, size_b // 4)
                    t = torch.ones(n, device=dev, dtype=torch.float32)
                    dist.all_reduce(t, op=dist.ReduceOp.SUM)
                    torch.cuda.synchronize()
                    if not torch.equal(t, torch.full_like(t, float(world))):
                        wrong += 1
                    t.fill_(1.0)
                    torch.cuda.synchronize()
                    t0 = time.perf_counter()
                    for _ in range(iters):
                        dist.all_reduce(t, op=dist.ReduceOp.SUM)
                    torch.cuda.synchronize()
                    elapsed = (time.perf_counter() - t0) / iters
                    factor = (2.0 * (world - 1) / world) if world > 1 else 1.0
                    eff_bytes = n * 4
                elif coll == "all-gather":
                    per = max(1, (size_b // max(world, 1)) // 4)
                    send = torch.full((per,), float(rank + 1), device=dev, dtype=torch.float32)
                    recv = torch.empty(per * world, device=dev, dtype=torch.float32)
                    dist.all_gather_into_tensor(recv, send)
                    torch.cuda.synchronize()
                    for r in range(world):
                        if not torch.equal(recv[r * per:(r + 1) * per], torch.full((per,), float(r + 1), device=dev, dtype=torch.float32)):
                            wrong += 1
                            break
                    torch.cuda.synchronize()
                    t0 = time.perf_counter()
                    for _ in range(iters):
                        dist.all_gather_into_tensor(recv, send)
                    torch.cuda.synchronize()
                    elapsed = (time.perf_counter() - t0) / iters
                    factor = ((world - 1) / world) if world > 1 else 1.0
                    eff_bytes = per * world * 4
                else:  # alltoall
                    per = max(1, size_b // max(world, 1))
                    send = torch.full((per * world,), rank % 251, device=dev, dtype=torch.uint8)
                    recv = torch.empty_like(send)
                    dist.all_to_all_single(recv, send)
                    torch.cuda.synchronize()
                    for r in range(world):
                        if not torch.equal(recv[r * per:(r + 1) * per], torch.full((per,), r % 251, device=dev, dtype=torch.uint8)):
                            wrong += 1
                            break
                    torch.cuda.synchronize()
                    t0 = time.perf_counter()
                    for _ in range(iters):
                        dist.all_to_all_single(recv, send)
                    torch.cuda.synchronize()
                    elapsed = (time.perf_counter() - t0) / iters
                    factor = ((world - 1) / world) if world > 1 else 1.0
                    eff_bytes = per * world
                busbw = (eff_bytes / elapsed / 1e9) * factor if elapsed > 0 else 0.0
                if math.isfinite(busbw) and busbw >= 0:
                    rows.append((eff_bytes, busbw))
        w_t = torch.tensor([wrong], device=dev, dtype=torch.int64)
        dist.all_reduce(w_t, op=dist.ReduceOp.SUM)
        if local_rank == 0:
            pathlib.Path(os.environ["SIGNAL_RESULT_PATH"]).write_text(
                json.dumps({"rows": rows, "wrongCount": int(w_t.item()), "worldSize": world}, sort_keys=True), encoding="utf-8"
            )
    finally:
        dist.destroy_process_group()

if __name__ == "__main__":
    main()
"""

def finish(verdict, reason, meas, code):
    meas["scriptResult"] = verdict
    for name, text in (("verdict", verdict), ("reason", reason),
                       ("measurements.json", json.dumps(meas, sort_keys=True, separators=(",", ":"), allow_nan=False))):
        (results_dir / name).write_text(text, encoding="utf-8")
    raise SystemExit(code)

def inconclusive(reason, message):
    finish("Inconclusive", reason, {
        "collective": collective, "coveredDevices": [], "coveredGPUCount": 0, "error": message,
        "minimumBusBandwidthGBps": 0.0, "observedGPUCount": 0, "peakBusBandwidthGBps": 0.0, "visibleDevices": [],
    }, 2)

try:
    min_floor = float((os.environ.get("NCCL_MIN_BUS_BANDWIDTH_GBPS") or "0").strip())
    if not math.isfinite(min_floor) or min_floor < 0:
        raise ValueError("NCCL_MIN_BUS_BANDWIDTH_GBPS must be a finite nonnegative number")
except ValueError as err:
    inconclusive("InvalidConfiguration", str(err))

per_size_floors = {}
raw_floors_json = (os.environ.get("NCCL_MIN_BUS_BANDWIDTH_GBPS_JSON") or "").strip()
if raw_floors_json:
    try:
        parsed_floors = json.loads(raw_floors_json)
        if not isinstance(parsed_floors, dict):
            raise ValueError("NCCL_MIN_BUS_BANDWIDTH_GBPS_JSON must be a JSON object")
        for sz_key, bw_val in parsed_floors.items():
            if not str(sz_key).isdigit() or int(sz_key) < 1:
                raise ValueError(f"invalid size key {sz_key!r} in NCCL_MIN_BUS_BANDWIDTH_GBPS_JSON")
            bw_num = float(bw_val)
            if not math.isfinite(bw_num) or bw_num < 0:
                raise ValueError(f"invalid floor {bw_val!r} in NCCL_MIN_BUS_BANDWIDTH_GBPS_JSON")
            per_size_floors[int(sz_key)] = bw_num
    except (ValueError, TypeError) as err:
        inconclusive("InvalidConfiguration", str(err))

raw_sizes = (os.environ.get("NCCL_MESSAGE_SIZES_BYTES") or "").strip()
if raw_sizes:
    req_sizes = [tok.strip() for tok in raw_sizes.split(",") if tok.strip()]
    if not req_sizes or any(not tok.isdigit() or int(tok) < 1 for tok in req_sizes):
        inconclusive("InvalidConfiguration", "NCCL_MESSAGE_SIZES_BYTES must be positive integer byte counts")
    req_ints = [int(tok) for tok in req_sizes]
    if not os.environ.get("NCCL_MIN_BYTES"):
        min_bytes_raw = str(min(req_ints))
    if not os.environ.get("NCCL_MAX_BYTES"):
        max_bytes_raw = str(max(req_ints))

if not (participant_count_raw.isdigit() and int(participant_count_raw) >= 1 and participant_index_raw.isdigit()):
    inconclusive("InvalidConfiguration", "CERTIFICATION_PARTICIPANT_COUNT must be >= 1 and CERTIFICATION_PARTICIPANT_INDEX must be a nonnegative integer")
participant_count = int(participant_count_raw)
participant_index = int(participant_index_raw)
if participant_index >= participant_count:
    inconclusive("InvalidConfiguration", "CERTIFICATION_PARTICIPANT_INDEX must be < CERTIFICATION_PARTICIPANT_COUNT")
if not (num_iters.isdigit() and int(num_iters) > 0 and num_cycles.isdigit() and int(num_cycles) > 0):
    inconclusive("InvalidConfiguration", "NCCL_NUM_ITERATIONS and NCCL_NUM_CYCLES must be positive integers")

expected_raw = (os.environ.get("EXPECTED_GPU_COUNT") or "0").strip()
if not expected_raw.isdigit():
    inconclusive("InvalidConfiguration", "EXPECTED_GPU_COUNT must be a nonnegative integer")
expected = int(expected_raw)

if not shutil.which("nvidia-smi"):
    inconclusive("NVIDIAInventoryUnavailable", "nvidia-smi is unavailable")
try:
    q = subprocess.run(["nvidia-smi", "--query-gpu=index", "--format=csv,noheader,nounits"],
                       capture_output=True, text=True, timeout=30, check=False)
except (subprocess.TimeoutExpired, OSError) as err:
    inconclusive("NVIDIAInventoryUnavailable", str(err))
if q.returncode != 0:
    inconclusive("NVIDIAInventoryUnavailable", q.stderr.strip()[:256] or "nvidia-smi failed")
observed = sum(1 for line in q.stdout.splitlines() if line.strip().isdigit())
if observed < 1:
    inconclusive("NVIDIAInventoryUnavailable", "no visible GPUs")
if expected > 0 and observed != expected:
    inconclusive("NVIDIAInventoryUnavailable", "visible GPU count mismatch")

COLLECTIVES = {
    "all-reduce": ("all_reduce_perf", [], {}),
    "all-gather": ("all_gather_perf", [], {}),
    "alltoall": ("alltoall_perf", ["-d", "uint8"], {}),
    "loopback": ("all_reduce_perf", [], {"NCCL_SHM_DISABLE": "1", "NCCL_P2P_DISABLE": "1"}),
}
if collective not in COLLECTIVES:
    inconclusive("InvalidConfiguration", "CERTIFICATION_NCCL_COLLECTIVE must be all-reduce, all-gather, alltoall, or loopback")
base_bin, extra_args, extra_env = COLLECTIVES[collective]

search_path = "/usr/local/cuda/bin:/usr/local/bin:/usr/bin:/bin:" + os.environ.get("PATH", "")
cands = (base_bin, f"{base_bin}_mpi", f"/usr/local/bin/{base_bin}", f"/usr/local/bin/{base_bin}_mpi", f"/opt/nccl-tests/build/{base_bin}")
binary_path = os.environ.get("NCCL_PERF_BIN", "") or next((r for c in cands if (r := shutil.which(c, path=search_path))), "")
has_nccl_bin = bool(binary_path and os.path.isfile(binary_path) and os.access(binary_path, os.X_OK))
torchrun_bin = shutil.which("torchrun", path=search_path) or ""
if not has_nccl_bin and not torchrun_bin:
    inconclusive("NCCLTestsUnavailable", f"neither nccl-tests ({base_bin}) nor torchrun found for {collective}")

env = {**os.environ, **extra_env, "PATH": search_path, "NCCL_DEBUG": os.environ.get("NCCL_DEBUG") or "WARN"}
if participant_count == 1 and collective != "loopback" and not env.get("NCCL_NET") and not env.get("NCCL_IB_DISABLE"):
    # Use NCCL_NET=Socket instead of NCCL_IB_DISABLE=1 for single-node runs:
    # HPC-X NCCL RDMA plugin v11 on ARM64 GB200 double-frees when IB init is
    # aborted via NCCL_IB_DISABLE=1, whereas NCCL_NET=Socket bypasses the IB
    # plugin cleanly while keeping full intra-node NVLink/P2P transport.
    env["NCCL_NET"] = "Socket"
if participant_count > 1:
    env.setdefault("TORCH_NCCL_ASYNC_ERROR_HANDLING", "1")
    env.setdefault("TORCH_NCCL_BLOCKING_WAIT", "1")

active_proc = None
def handle_signal(sig, _frame):
    if active_proc is not None and active_proc.poll() is None:
        try:
            active_proc.terminate()
            active_proc.wait(timeout=10)
        except (subprocess.TimeoutExpired, OSError):
            try:
                active_proc.kill()
                active_proc.wait(timeout=5)
            except (subprocess.TimeoutExpired, OSError):
                pass
    raise SystemExit(128 + sig)

for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
    signal.signal(sig, handle_signal)

log_path = results_dir / "artifacts" / f"nccl-{collective}.log"
sized_bws, wrong_count, rc = [], 0, 0

if has_nccl_bin and participant_count == 1:
    with log_path.open("w", encoding="utf-8") as log_fp:
        active_proc = subprocess.Popen(
            [binary_path, "-b", min_bytes_raw, "-e", max_bytes_raw, "-f", "2", "-g", str(observed), "-n", num_iters, "-N", num_cycles, *extra_args],
            env=env, stdout=log_fp, stderr=subprocess.STDOUT,
        )
        try:
            rc = active_proc.wait()
        finally:
            active_proc = None
    num = r"[0-9]+(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?"
    row_re = re.compile(rf"^\s*(\d+)\s+\d+\s+\S+\s+\S+\s+-?\d+\s+{num}\s+{num}\s+({num})\s+(\S+)\s+{num}\s+{num}\s+({num})\s+(\S+)")
    for line in log_path.read_text(encoding="utf-8", errors="replace").splitlines():
        if m := row_re.match(line):
            sz = int(m.group(1))
            for tok in (m.group(3), m.group(5)):
                wrong_count += int(tok) if tok.isdigit() else (0 if tok.upper() == "N/A" else 1)
            for v in (float(m.group(2)), float(m.group(4))):
                if math.isfinite(v) and v >= 0:
                    sized_bws.append((sz, v))
else:
    with tempfile.TemporaryDirectory() as tmp:
        script_path, out_path = pathlib.Path(tmp) / "nccl_bench.py", pathlib.Path(tmp) / "result.json"
        script_path.write_text(TORCH_NCCL_CODE, encoding="utf-8")
        bench_env = {
            **env, "SIGNAL_COLL": collective, "SIGNAL_MIN_BYTES": min_bytes_raw, "SIGNAL_MAX_BYTES": max_bytes_raw,
            "SIGNAL_ITERS": num_iters, "SIGNAL_CYCLES": num_cycles, "SIGNAL_RESULT_PATH": str(out_path),
        }
        if not torchrun_bin:
            inconclusive("NCCLTestsUnavailable", f"torchrun is required for multi-node ({participant_count} participants) {collective}")
        if participant_count > 1:
            torch_cmd = [
                torchrun_bin,
                f"--nnodes={participant_count}",
                f"--node-rank={participant_index}",
                f"--nproc-per-node={observed}",
                "--rdzv-backend=c10d",
                f"--rdzv-id={rdzv_id}",
                f"--rdzv-endpoint={master_addr}:{master_port}",
                str(script_path),
            ]
        else:
            torch_cmd = [torchrun_bin, "--standalone", "--nnodes=1", f"--nproc-per-node={observed}", str(script_path)]
        with log_path.open("w", encoding="utf-8") as log_fp:
            active_proc = subprocess.Popen(
                torch_cmd,
                env=bench_env, stdout=log_fp, stderr=subprocess.STDOUT,
            )
            try:
                rc = active_proc.wait()
            finally:
                active_proc = None
        if rc == 0 and out_path.exists():
            payload = json.loads(out_path.read_text(encoding="utf-8"))
            wrong_count = int(payload.get("wrongCount") or 0)
            sized_bws = [(int(sz), float(bw)) for sz, bw in payload.get("rows") or [] if math.isfinite(bw) and bw >= 0]

all_bws = [bw for _, bw in sized_bws]
large_bws = [bw for sz, bw in sized_bws if sz >= (1 << 20)]
peak_bw = max(all_bws) if all_bws else 0.0
min_bw = min(large_bws) if large_bws else (min(all_bws) if all_bws else 0.0)
visible = [f"gpu-index-{i}" for i in range(observed)]
ok = rc == 0 and bool(all_bws) and wrong_count == 0
measurements = {
    "collective": collective, "coveredDevices": visible if ok else [], "coveredGPUCount": observed if ok else 0,
    "minimumBusBandwidthGBps": round(min_bw, 3), "ncclExitCode": rc, "observedGPUCount": observed,
    "peakBusBandwidthGBps": round(peak_bw, 3), "visibleDevices": visible, "wrongCount": wrong_count,
}
if rc != 0 or not all_bws or wrong_count > 0:
    tail = "\n".join(log_path.read_text(encoding="utf-8", errors="replace").splitlines()[-40:])
    if tail:
        print(tail, file=sys.stderr)
if rc != 0:
    finish("Fail", "NCCLBenchmarkFailed", measurements, 1)
if not all_bws:
    finish("Inconclusive", "NCCLOutputUnparsed", measurements, 2)
if wrong_count > 0:
    finish("Fail", "NCCLDataCorruptionDetected", measurements, 1)
if min_floor > 0 and peak_bw < min_floor:
    finish("Fail", "NCCLBandwidthBelowThreshold", measurements, 1)
if per_size_floors:
    bws_by_size = {}
    for sz, bw in sized_bws:
        bws_by_size.setdefault(sz, []).append(bw)
    for req_sz, floor_bw in sorted(per_size_floors.items()):
        if req_sz not in bws_by_size:
            measurements["missingFloorSizeBytes"] = req_sz
            finish("Fail", "NCCLMissingFloorSizeMeasurement", measurements, 1)
        worst_bw = min(bws_by_size[req_sz])
        measurements[f"busBandwidth_{req_sz}B_GBps"] = round(worst_bw, 3)
        if worst_bw < floor_bw:
            finish("Fail", "NCCLBandwidthBelowThreshold", measurements, 1)
finish("Pass", "NCCLCollectivePassed", measurements, 0)
PY
