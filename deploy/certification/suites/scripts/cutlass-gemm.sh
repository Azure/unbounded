#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

exec python3 - "$@" <<'PY'
import concurrent.futures, csv, json, math, os, pathlib, re, shutil, signal, subprocess, sys, threading, time

results_dir = pathlib.Path(os.environ.get("CERTIFICATION_RESULTS_DIR") or "/results")
results_dir.mkdir(parents=True, exist_ok=True)
DCGM_TARGET_GFLOPS = {
    "h100": 29250.0, "h200": 32218.0, "a100": 6975.0, "l40s": 30000.0, "l40": 25900.0,
    "b200": 33843.0, "gb200": 33843.0, "b300": 36825.0, "gb300": 46631.0, "rtxpro6000": 39306.0,
}
ARCHS = ("GB300", "GB200", "B300", "B200", "H200", "H100", "A100", "L40S", "L40", "RTX PRO 6000")
PYTORCH_CODE = (
    "import json,sys,time,torch\n"
    "g,dur,win=int(sys.argv[1]),int(sys.argv[2]),int(sys.argv[3]);n=8192;torch.cuda.set_device(0)\n"
    "a=torch.randn((n,n),device='cuda',dtype=torch.float32);b=torch.randn((n,n),device='cuda',dtype=torch.float32)\n"
    "for _ in range(3): torch.matmul(a,b)\n"
    "torch.cuda.synchronize();dl=time.monotonic()+dur;mx=0.0;s=0;flops=2.0*n*n*n\n"
    "while time.monotonic()<dl or s==0:\n"
    " we=min(dl,time.monotonic()+win);t0=time.perf_counter();it=0\n"
    " while time.monotonic()<we or it==0: torch.matmul(a,b);it+=1\n"
    " torch.cuda.synchronize();el=time.perf_counter()-t0\n"
    " if el>0: mx=max(mx,(flops*it)/el/1e12)\n"
    " s+=1\n"
    "print(json.dumps({'gpu':g,'max_tflops':mx,'samples':s}))\n"
)

def finish(verdict, reason, meas, code):
    meas["scriptResult"] = verdict
    for name, text in (("verdict", verdict), ("reason", reason),
                       ("measurements.json", json.dumps(meas, sort_keys=True, separators=(",", ":"), allow_nan=False))):
        (results_dir / name).write_text(text, encoding="utf-8")
    raise SystemExit(code)

try:
    duration_seconds = int((os.environ.get("NVCRE_GEMM_DURATION_SECONDS") or "1800").strip())
    sample_seconds = int((os.environ.get("NVCRE_GEMM_SAMPLE_SECONDS") or "30").strip())
    min_ratio_percent = float((os.environ.get("NVCRE_GEMM_MIN_RATIO_PERCENT") or "95").strip())
    floor_override = float((os.environ.get("NVCRE_GEMM_FLOOR_TFLOPS") or "0").strip())
    expected_gpu_count = int((os.environ.get("EXPECTED_GPU_COUNT") or "0").strip())
    target_override = float((os.environ.get("NVCRE_GEMM_TARGET_GFLOPS") or "0").strip())
except ValueError as err:
    finish("Inconclusive", "InvalidGemmConfiguration", {"error": str(err)}, 2)

if (duration_seconds < 1 or sample_seconds < 1 or expected_gpu_count < 0
        or any(not math.isfinite(x) or x < 0 for x in (min_ratio_percent, floor_override, target_override))):
    finish("Inconclusive", "InvalidGemmConfiguration", {}, 2)

if not shutil.which("nvidia-smi"):
    finish("Inconclusive", "NVIDIAInventoryUnavailable", {}, 2)
try:
    proc = subprocess.run(["nvidia-smi", "--query-gpu=index,name", "--format=csv,noheader,nounits"],
                          check=False, capture_output=True, text=True, timeout=30)
except (subprocess.TimeoutExpired, OSError) as err:
    finish("Inconclusive", "NVIDIAInventoryQueryFailed", {"error": str(err)}, 2)
if proc.returncode != 0:
    finish("Inconclusive", "NVIDIAInventoryQueryFailed", {}, 2)

rows = [[c.strip() for c in next(csv.reader([l]))] for l in proc.stdout.splitlines() if l.strip()]
rows = [r for r in rows if len(r) >= 2 and r[0].isdigit()]
gpu_count = len(rows)
if gpu_count < 1 or (expected_gpu_count > 0 and gpu_count != expected_gpu_count):
    finish("Inconclusive", "UnexpectedGPUCount", {"observedGPUCount": gpu_count, "coveredGPUCount": 0}, 2)

arch = next((t.lower().replace(" ", "") for t in ARCHS if t in rows[0][1].upper()), "unknown")
target_gflops = target_override if target_override > 0 else DCGM_TARGET_GFLOPS.get(arch, 0.0)
floor_tflops = floor_override if floor_override > 0 else ((target_gflops * (min_ratio_percent / 100.0)) / 1000.0 if target_gflops > 0 else 0.0)
cutlass_bin = shutil.which("cutlass_profiler")
visible = [f"gpu-index-{i}" for i in range(gpu_count)]
gflops_re = re.compile(r"GFLOPs:\s*([0-9]+(?:\.[0-9]+)?)", re.IGNORECASE)

procs_lock, active_procs, stop_event = threading.Lock(), set(), threading.Event()

def terminate_active():
    stop_event.set()
    with procs_lock:
        procs = list(active_procs)
    for p in procs:
        if p.poll() is None:
            try:
                p.terminate()
            except OSError:
                pass
    deadline = time.monotonic() + 5
    for p in procs:
        if p.poll() is None:
            try:
                p.wait(timeout=max(0.1, deadline - time.monotonic()))
            except (subprocess.TimeoutExpired, OSError):
                try:
                    p.kill()
                    p.wait(timeout=2)
                except (subprocess.TimeoutExpired, OSError):
                    pass

def handle_signal(sig, _frame):
    terminate_active()
    raise SystemExit(128 + sig)

for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
    signal.signal(sig, handle_signal)

def run_child(cmd, env, timeout_s):
    if stop_event.is_set():
        raise RuntimeError("cancelled")
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    with procs_lock:
        if stop_event.is_set():
            p.terminate()
            raise RuntimeError("cancelled")
        active_procs.add(p)
    try:
        stdout, stderr = p.communicate(timeout=timeout_s)
        return p.returncode, stdout, stderr
    except subprocess.TimeoutExpired:
        p.terminate()
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait(timeout=2)
        raise
    finally:
        with procs_lock:
            active_procs.discard(p)

def run_cutlass(gpu_index):
    env = {**os.environ, "CUDA_VISIBLE_DEVICES": str(gpu_index)}
    deadline, max_tflops, samples = time.monotonic() + duration_seconds, 0.0, 0
    cmd = [cutlass_bin, "--operation=Gemm", "--A=f32:column", "--B=f32:column", "--C=f32:column", "--D=f32:column",
           "--accumulator-type=f32", "--m=8192", "--n=8192", "--k=8192", "--profiling-iterations=50", "--warmup-iterations=5"]
    while not stop_event.is_set() and (time.monotonic() < deadline or samples == 0):
        rc, stdout, _ = run_child(cmd, env, max(sample_seconds * 4, 120))
        if rc != 0:
            raise RuntimeError(f"cutlass_profiler exited {rc} on gpu {gpu_index}")
        for m in gflops_re.finditer(stdout):
            tflops = float(m.group(1)) / 1000.0
            if math.isfinite(tflops) and tflops > max_tflops:
                max_tflops = tflops
        samples += 1
    if max_tflops <= 0:
        raise RuntimeError(f"no GFLOPs reported by cutlass_profiler on gpu {gpu_index}")
    return gpu_index, max_tflops, samples

def run_pytorch(gpu_index):
    rc, stdout, stderr = run_child(
        [sys.executable, "-c", PYTORCH_CODE, str(gpu_index), str(duration_seconds), str(sample_seconds)],
        {**os.environ, "CUDA_VISIBLE_DEVICES": str(gpu_index)},
        duration_seconds + 300,
    )
    if rc != 0:
        raise RuntimeError(f"pytorch gemm failed on gpu {gpu_index}: {stderr.strip()[:256]}")
    p = json.loads(stdout.strip().splitlines()[-1])
    return gpu_index, float(p["max_tflops"]), int(p["samples"])

results = {}
pool = concurrent.futures.ThreadPoolExecutor(max_workers=gpu_count)
try:
    futs = [pool.submit(run_cutlass if cutlass_bin else run_pytorch, i) for i in range(gpu_count)]
    for fut in concurrent.futures.as_completed(futs):
        idx, max_tflops, samples = fut.result()
        results[idx] = {"maxTflops": round(max_tflops, 3), "samples": samples}
except Exception as err:
    terminate_active()
    pool.shutdown(wait=False, cancel_futures=True)
    finish("Inconclusive", "GemmExecutionFailed", {"coveredDevices": [], "coveredGPUCount": 0,
           "error": str(err)[:512], "observedGPUCount": gpu_count, "visibleDevices": visible}, 2)
else:
    pool.shutdown(wait=True)

achieved = [results[i]["maxTflops"] for i in sorted(results)]
failed = [i for i in sorted(results) if floor_tflops > 0 and results[i]["maxTflops"] < floor_tflops]
measurements = {
    "coveredDevices": visible, "coveredGPUCount": len(results), "failedGPUCount": len(failed),
    "floorTflops": round(floor_tflops, 3), "gpuArchitecture": arch,
    "maxAchievedTflops": max(achieved), "minAchievedTflops": min(achieved),
    "observedGPUCount": gpu_count, "visibleDevices": visible,
}
finish("Fail", "GemmBelowFloor", measurements, 1) if failed else finish("Pass", "GemmSoakPassed", measurements, 0)
PY
