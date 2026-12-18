#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

exec python3 - "$@" <<'PY'
import json, math, os, pathlib, shutil, signal, subprocess, sys, tempfile

results_dir = pathlib.Path(os.environ.get("CERTIFICATION_RESULTS_DIR") or "/results")
(results_dir / "artifacts").mkdir(parents=True, exist_ok=True)

TRAIN_CODE = r"""
import json, math, os, pathlib, time, torch, torch.distributed as dist, torch.nn as nn
from torch.nn.parallel import DistributedDataParallel

class Block(nn.Module):
    def __init__(self, h=1024, heads=16):
        super().__init__()
        self.attn = nn.MultiheadAttention(h, heads, batch_first=True)
        self.ln1, self.ln2 = nn.LayerNorm(h), nn.LayerNorm(h)
        self.mlp = nn.Sequential(nn.Linear(h, h * 4), nn.GELU(), nn.Linear(h * 4, h))

    def forward(self, x):
        h = self.ln1(x)
        x = x + self.attn(h, h, h, need_weights=False)[0]
        return x + self.mlp(self.ln2(x))

def finite_loss(val):
    return round(val, 6) if math.isfinite(val) else 0.0

def main():
    rank, local_rank, world_size = int(os.environ["RANK"]), int(os.environ["LOCAL_RANK"]), int(os.environ["WORLD_SIZE"])
    steps, warmup = int(os.environ["NEMOTRON_STEPS"]), int(os.environ["NEMOTRON_WARMUP_STEPS"])
    seq_len, batch_size = int(os.environ["NEMOTRON_SEQUENCE_LENGTH"]), int(os.environ["NEMOTRON_MICRO_BATCH_SIZE"])
    vocab, h = 32768, 1024
    torch.cuda.set_device(local_rank)
    dist.init_process_group(backend="nccl")
    try:
        dev = torch.device(f"cuda:{local_rank}")
        model = nn.Sequential(nn.Embedding(vocab, h), *[Block(h) for _ in range(8)], nn.Linear(h, vocab, bias=False))
        ddp = DistributedDataParallel(model.to(device=dev, dtype=torch.bfloat16), device_ids=[local_rank])
        opt, loss_fn = torch.optim.AdamW(ddp.parameters(), lr=1e-4), nn.CrossEntropyLoss()
        losses, non_finite, total_tokens, timed = [], 0, 0, 0.0
        for step in range(warmup + steps):
            tokens = torch.randint(0, vocab, (batch_size, seq_len), device=dev)
            targets = torch.randint(0, vocab, (batch_size, seq_len), device=dev)
            torch.cuda.synchronize()
            t0 = time.perf_counter()
            opt.zero_grad(set_to_none=True)
            loss = loss_fn(ddp(tokens).view(-1, vocab), targets.view(-1))
            loss.backward()
            val = float(loss.item())
            if not math.isfinite(val) or any(p.grad is not None and not torch.isfinite(p.grad).all() for p in ddp.parameters()):
                non_finite += 1
            opt.step()
            torch.cuda.synchronize()
            if step >= warmup:
                losses.append(val)
                total_tokens += batch_size * seq_len * world_size
                timed += time.perf_counter() - t0
        nf_t = torch.tensor([non_finite], device=dev, dtype=torch.int64)
        dist.all_reduce(nf_t, op=dist.ReduceOp.SUM)
        if rank == 0:
            tps = total_tokens / timed if timed > 0 else 0.0
            pathlib.Path(os.environ["NEMOTRON_RESULT_PATH"]).write_text(json.dumps({
                "finalLoss": finite_loss(losses[-1]) if losses else 0.0,
                "initialLoss": finite_loss(losses[0]) if losses else 0.0,
                "nonFiniteGradientCount": int(nf_t.item()), "steps": len(losses),
                "tokensPerSecond": round(tps, 3) if math.isfinite(tps) else 0.0, "worldSize": world_size,
            }, sort_keys=True, allow_nan=False), encoding="utf-8")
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

def empty_meas(visible, error=None):
    m = {"coveredDevices": [], "finalLoss": 0.0, "initialLoss": 0.0, "nonFiniteGradientCount": 0,
         "steps": 0, "tokensPerSecond": 0.0, "visibleDevices": visible, "worldSize": 0}
    return {**m, "error": error} if error is not None else m

try:
    min_tps = float((os.environ.get("NEMOTRON_MIN_TOKENS_PER_SECOND") or "0").strip())
    max_ratio = float((os.environ.get("NEMOTRON_MAXIMUM_LOSS_RATIO") or "2.0").strip())
    expected_raw = (os.environ.get("EXPECTED_GPU_COUNT") or "0").strip()
    if not expected_raw.isdigit():
        raise ValueError("EXPECTED_GPU_COUNT must be a nonnegative integer")
    expected = int(expected_raw)
    steps_raw = (os.environ.get("NEMOTRON_STEPS") or "20").strip()
    warmup_raw = (os.environ.get("NEMOTRON_WARMUP_STEPS") or "2").strip()
    seq_raw = (os.environ.get("NEMOTRON_SEQUENCE_LENGTH") or "2048").strip()
    batch_raw = (os.environ.get("NEMOTRON_MICRO_BATCH_SIZE") or "1").strip()
    if (not math.isfinite(min_tps) or min_tps < 0 or not math.isfinite(max_ratio) or max_ratio <= 0
            or not (steps_raw.isdigit() and int(steps_raw) > 0)
            or not warmup_raw.isdigit()
            or not (seq_raw.isdigit() and int(seq_raw) > 0)
            or not (batch_raw.isdigit() and int(batch_raw) > 0)):
        raise ValueError("invalid nemotron numeric configuration")
except ValueError as err:
    finish("Inconclusive", "InvalidConfiguration", empty_meas([], str(err)), 2)

if not shutil.which("nvidia-smi"):
    finish("Inconclusive", "NVIDIAInventoryUnavailable", empty_meas([], "nvidia-smi is unavailable"), 2)
if not shutil.which("torchrun"):
    finish("Inconclusive", "TrainingRuntimeUnavailable", empty_meas([], "torchrun is unavailable"), 2)

try:
    q = subprocess.run(["nvidia-smi", "--query-gpu=index", "--format=csv,noheader,nounits"],
                       capture_output=True, text=True, timeout=30, check=False)
except (subprocess.TimeoutExpired, OSError) as err:
    finish("Inconclusive", "NVIDIAInventoryUnavailable", empty_meas([], str(err)), 2)
if q.returncode != 0:
    finish("Inconclusive", "NVIDIAInventoryUnavailable", empty_meas([], q.stderr.strip()[:256] or "nvidia-smi failed"), 2)
observed = sum(1 for line in q.stdout.splitlines() if line.strip().isdigit())
if observed < 1:
    finish("Inconclusive", "NVIDIAInventoryUnavailable", empty_meas([], "no visible GPUs"), 2)
if expected > 0 and observed != expected:
    finish("Inconclusive", "NVIDIAInventoryUnavailable", empty_meas([], "visible GPU count mismatch"), 2)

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

visible = [f"gpu-index-{i}" for i in range(observed)]
with tempfile.TemporaryDirectory() as tmp:
    train_script, train_output = pathlib.Path(tmp) / "train.py", pathlib.Path(tmp) / "result.json"
    train_script.write_text(TRAIN_CODE, encoding="utf-8")
    env = {
        **os.environ,
        "NEMOTRON_STEPS": steps_raw,
        "NEMOTRON_WARMUP_STEPS": warmup_raw,
        "NEMOTRON_SEQUENCE_LENGTH": seq_raw,
        "NEMOTRON_MICRO_BATCH_SIZE": batch_raw,
        "NEMOTRON_RESULT_PATH": str(train_output),
        "MEGATRON_PATH": os.environ.get("MEGATRON_PATH") or "/opt/megatron-lm",
    }
    with (results_dir / "artifacts" / "nemotron5-8b.stdout").open("w", encoding="utf-8") as out_fp, \
         (results_dir / "artifacts" / "nemotron5-8b.stderr").open("w", encoding="utf-8") as err_fp:
        active_proc = subprocess.Popen(
            ["torchrun", "--standalone", "--nnodes=1", f"--nproc-per-node={observed}", str(train_script)],
            env=env, stdout=out_fp, stderr=err_fp,
        )
        try:
            rc = active_proc.wait()
        finally:
            active_proc = None
    if rc != 0 or not train_output.exists():
        err_tail = "\n".join((results_dir / "artifacts" / "nemotron5-8b.stderr").read_text(encoding="utf-8", errors="replace").splitlines()[-40:])
        if err_tail:
            print(err_tail, file=sys.stderr)
        finish("Fail" if rc != 0 else "Inconclusive", "TrainingExecutionFailed", empty_meas(visible), 1 if rc != 0 else 2)
    try:
        data = json.loads(train_output.read_text(encoding="utf-8"))
    except json.JSONDecodeError as err:
        finish("Inconclusive", "TrainingOutputInvalidJSON", empty_meas(visible, str(err)), 2)
    if not isinstance(data, dict):
        finish("Inconclusive", "TrainingOutputInvalidJSON", empty_meas(visible, "expected JSON object"), 2)

for key in ("initialLoss", "finalLoss", "tokensPerSecond"):
    val = data.get(key, 0.0)
    if isinstance(val, bool) or not isinstance(val, (int, float)) or not math.isfinite(val):
        if key in ("initialLoss", "finalLoss"):
            data["nonFiniteGradientCount"] = max(int(data.get("nonFiniteGradientCount") or 0), 1)
        data[key] = 0.0

data["visibleDevices"] = data["coveredDevices"] = visible
for cond, reason in (
    (data.get("worldSize") != observed, "UnexpectedWorldSize"),
    (int(data.get("nonFiniteGradientCount") or 0) > 0, "NonFiniteGradients"),
    (min_tps > 0 and data["tokensPerSecond"] < min_tps, "ThroughputBelowThreshold"),
    (data["initialLoss"] > 0 and data["finalLoss"] > data["initialLoss"] * max_ratio, "LossDiverged"),
):
    if cond:
        finish("Fail", reason, data, 1)
finish("Pass", "Nemotron5TrainingPassed", data, 0)
PY
