#!/usr/bin/env bash
set -euo pipefail

results_dir="${CERTIFICATION_RESULTS_DIR:-/results}"
mkdir -p "${results_dir}"

python3 - "${results_dir}" <<'PY'
import json
import os
import pathlib
import re
import subprocess
import sys

root = pathlib.Path(sys.argv[1])


def finish(verdict, reason, measurements, status):
    root.joinpath("verdict").write_text(verdict, encoding="utf-8")
    root.joinpath("reason").write_text(reason, encoding="utf-8")
    root.joinpath("measurements.txt").write_text(
        json.dumps(measurements, sort_keys=True, separators=(",", ":")),
        encoding="utf-8",
    )
    raise SystemExit(status)


expected_product = os.environ.get("EXPECTED_GPU_PRODUCT_REGEX", "")
if not expected_product:
    finish("Inconclusive", "InputMissing", {"missing": "EXPECTED_GPU_PRODUCT_REGEX"}, 2)

try:
    product_pattern = re.compile(expected_product)
except re.error as error:
    finish("Inconclusive", "InvalidInput", {"error": str(error)}, 2)

try:
    result = subprocess.run(
        [
            "nvidia-smi",
            "--query-gpu=index,name,uuid",
            "--format=csv,noheader,nounits",
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
except (OSError, subprocess.TimeoutExpired) as error:
    finish("Inconclusive", "GPUInventoryUnavailable", {"error": str(error)}, 2)

if result.returncode != 0:
    finish(
        "Inconclusive",
        "GPUInventoryUnavailable",
        {"stderr": result.stderr[-512:]},
        2,
    )

rows = [line.strip() for line in result.stdout.splitlines() if line.strip()]
measurements = {"visibleGpuCount": len(rows), "cudaInitialized": False}
if len(rows) != 1:
    finish("Fail", "UnexpectedGPUCount", measurements, 1)

fields = [field.strip() for field in rows[0].split(",")]
if len(fields) != 3 or fields[0] != "0" or not product_pattern.fullmatch(fields[1]):
    measurements["observedProduct"] = fields[1] if len(fields) > 1 else ""
    finish("Fail", "UnexpectedGPUIdentity", measurements, 1)

try:
    import torch

    count = torch.cuda.device_count()
    if count == 1:
        torch.zeros(1, device="cuda:0").add_(1)
        measurements["cudaInitialized"] = True
except Exception as error:
    measurements["cudaError"] = type(error).__name__
    finish("Inconclusive", "CUDAInitializationFailed", measurements, 2)

if not measurements["cudaInitialized"]:
    finish("Fail", "CUDADeviceUnavailable", measurements, 1)

finish("Pass", "SingleGPUDeviceDelivered", measurements, 0)
PY
