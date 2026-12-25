#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

exec python3 - "$@" <<'PY'
import csv, json, os, pathlib, re, shutil, subprocess

results_dir = pathlib.Path(os.environ.get("CERTIFICATION_RESULTS_DIR") or "/results")
results_dir.mkdir(parents=True, exist_ok=True)
ARCHS = ("GB300", "GB200", "B300", "B200", "H200", "H100", "A100", "L40S", "L40", "RTX PRO 6000")

def finish(verdict, reason, meas, code):
    meas["scriptResult"] = verdict
    for name, text in (("verdict", verdict), ("reason", reason),
                       ("measurements.json", json.dumps(meas, sort_keys=True, separators=(",", ":"), allow_nan=False))):
        (results_dir / name).write_text(text, encoding="utf-8")
    raise SystemExit(code)

def parse_gpu_arch(product):
    u = product.upper()
    return next((t.lower().replace(" ", "") for t in ARCHS if t in u), "unknown")

expected_raw = (os.environ.get("EXPECTED_GPU_COUNT") or "0").strip()
if not expected_raw.isdigit():
    finish("Inconclusive", "InvalidExpectedGPUCount", {}, 2)
expected_count = int(expected_raw)

max_ecc_raw = (os.environ.get("MAX_UNCORRECTABLE_ECC") or "0").strip()
if not max_ecc_raw.isdigit():
    finish("Inconclusive", "InvalidMaxECC", {}, 2)
max_ecc = int(max_ecc_raw)

product_pattern = None
if regex := os.environ.get("EXPECTED_GPU_PRODUCT_REGEX", "").strip():
    try:
        product_pattern = re.compile(regex)
    except re.error as err:
        finish("Inconclusive", "InvalidProductRegex", {"error": str(err)}, 2)

if not shutil.which("nvidia-smi"):
    finish("Inconclusive", "NVIDIAInventoryUnavailable", {}, 2)
try:
    proc = subprocess.run(
        ["nvidia-smi", "--query-gpu=index,name,driver_version,ecc.errors.uncorrected.aggregate.total", "--format=csv,noheader,nounits"],
        check=False, capture_output=True, text=True, timeout=30,
    )
except (subprocess.TimeoutExpired, OSError) as err:
    finish("Inconclusive", "NVIDIAInventoryQueryFailed", {"error": str(err)}, 2)
if proc.returncode != 0:
    finish("Inconclusive", "NVIDIAInventoryQueryFailed", {"stderr": proc.stderr.strip()[:512]}, 2)

rows = [[c.strip() for c in next(csv.reader([line]))] for line in proc.stdout.splitlines() if line.strip()]
if not rows:
    finish("Fail", "NoGPUsObserved", {"observedGPUCount": 0, "coveredGPUCount": 0, "eccUncorrectableCount": 0}, 1)

indices, products, drivers, ecc_total = [], set(), set(), 0
for row in rows:
    if len(row) != 4 or not row[0].isdigit():
        finish("Inconclusive", "MalformedGPUInventoryRow", {}, 2)
    indices.append(int(row[0]))
    products.add(row[1])
    drivers.add(row[2])
    if row[3].isdigit():
        ecc_total += int(row[3])

indices.sort()
observed = len(indices)
devices = [f"gpu-index-{i}" for i in range(observed)]
measurements = {
    "observedGPUCount": observed, "coveredGPUCount": observed, "eccUncorrectableCount": ecc_total,
    "gpuArchitecture": parse_gpu_arch(next(iter(products))) if len(products) == 1 else "mixed",
    "visibleDevices": devices, "coveredDevices": devices,
}
for cond, reason in (
    (indices != list(range(observed)), "NonContiguousGPUIndices"),
    (len(drivers) != 1, "InconsistentDriverVersions"),
    (expected_count > 0 and observed != expected_count, "UnexpectedGPUCount"),
    (product_pattern is not None and any(not product_pattern.search(p) for p in products), "UnexpectedGPUProduct"),
    (ecc_total > max_ecc, "UncorrectableECCErrors"),
):
    if cond:
        finish("Fail", reason, measurements, 1)
finish("Pass", "GPUInventoryVerified", measurements, 0)
PY
