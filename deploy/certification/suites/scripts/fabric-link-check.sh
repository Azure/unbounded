#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail

exec python3 - "$@" <<'PY'
import json, os, pathlib, shutil, subprocess, sys

results_dir = pathlib.Path(os.environ.get("CERTIFICATION_RESULTS_DIR") or "/results")
results_dir.mkdir(parents=True, exist_ok=True)
ib_root = pathlib.Path(os.environ.get("CERTIFICATION_IB_SYSFS") or "/sys/class/infiniband")

def finish(verdict, reason, meas, code):
    meas["scriptResult"] = verdict
    for name, text in (("verdict", verdict), ("reason", reason),
                       ("measurements.json", json.dumps(meas, sort_keys=True, separators=(",", ":"), allow_nan=False))):
        (results_dir / name).write_text(text, encoding="utf-8")
    raise SystemExit(code)

def parse_nonneg_int(env_key, default="0"):
    raw = (os.environ.get(env_key) or default).strip()
    if not raw.isdigit():
        finish("Inconclusive", "InvalidConfiguration", {"error": f"{env_key} must be a nonnegative integer"}, 2)
    return int(raw)

min_active_links = parse_nonneg_int("EXPECTED_MIN_ACTIVE_LINKS", "1")
max_down_links = parse_nonneg_int("MAX_FABRIC_DOWN_LINKS", "0")
max_link_errors = parse_nonneg_int("MAX_FABRIC_LINK_ERRORS", "0")

observed_gpus = 0
if shutil.which("nvidia-smi"):
    try:
        q = subprocess.run(["nvidia-smi", "--query-gpu=index", "--format=csv,noheader,nounits"],
                           capture_output=True, text=True, timeout=30, check=False)
        if q.returncode == 0:
            observed_gpus = sum(1 for line in q.stdout.splitlines() if line.strip().isdigit())
    except (subprocess.TimeoutExpired, OSError):
        pass

ERROR_COUNTERS = (
    "symbol_error",
    "link_downed",
    "link_error_recovery",
    "port_rcv_errors",
    "port_xmit_discards",
    "excessive_buffer_overrun_errors",
)

active_links, down_links, link_errors = 0, 0, 0
bad_ports = []

if not ib_root.is_dir():
    finish("Inconclusive", "InfiniBandSysfsUnavailable", {
        "activeLinkCount": 0, "downLinkCount": 0, "linkErrorCount": 0, "observedGPUCount": observed_gpus,
    }, 2)

for dev in sorted(ib_root.iterdir()):
    ports_dir = dev / "ports"
    if not ports_dir.is_dir():
        continue
    for port in sorted(ports_dir.iterdir()):
        state_file = port / "state"
        if not state_file.is_file():
            continue
        state_txt = state_file.read_text(encoding="utf-8", errors="replace").strip().upper()
        if "ACTIVE" in state_txt:
            active_links += 1
        else:
            down_links += 1
            bad_ports.append(f"{dev.name}:{port.name}={state_txt}")
        counters_dir = port / "counters"
        if counters_dir.is_dir():
            for cname in ERROR_COUNTERS:
                cf = counters_dir / cname
                if cf.is_file():
                    val_txt = cf.read_text(encoding="utf-8", errors="replace").strip()
                    if val_txt.isdigit() and int(val_txt) > 0:
                        link_errors += int(val_txt)
                        bad_ports.append(f"{dev.name}:{port.name}/{cname}={val_txt}")

measurements = {
    "activeLinkCount": active_links,
    "downLinkCount": down_links,
    "linkErrorCount": link_errors,
    "observedGPUCount": observed_gpus,
}
if active_links == 0 and down_links == 0:
    finish("Inconclusive", "NoInfiniBandPortsObserved", measurements, 2)
if bad_ports:
    print("Fabric link anomalies: " + ", ".join(bad_ports[:20]), file=sys.stderr)

if down_links > max_down_links:
    finish("Fail", "FabricLinksDown", measurements, 1)
if link_errors > max_link_errors:
    finish("Fail", "FabricLinkErrorsDetected", measurements, 1)
if min_active_links > 0 and active_links < min_active_links:
    finish("Fail", "InsufficientActiveFabricLinks", measurements, 1)
finish("Pass", "FabricLinksHealthy", measurements, 0)
PY
