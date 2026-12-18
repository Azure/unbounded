#!/usr/bin/env bash
set -euo pipefail

results_dir="${CERTIFICATION_RESULTS_DIR:-/results}"
mkdir -p "${results_dir}"

python3 - "${results_dir}" <<'PY'
import csv
import hashlib
import json
import math
import os
import pathlib
import re
import shutil
import socket
import struct
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request

root = pathlib.Path(sys.argv[1])


def finish(verdict, reason, measurements, status):
    root.joinpath("verdict").write_text(verdict, encoding="utf-8")
    root.joinpath("reason").write_text(reason, encoding="utf-8")
    root.joinpath("measurements.txt").write_text(
        json.dumps(measurements, sort_keys=True, separators=(",", ":")),
        encoding="utf-8",
    )
    raise SystemExit(status)


endpoint = os.environ.get("DCGM_METRICS_ENDPOINT", "")
required_raw = os.environ.get("DCGM_REQUIRED_METRICS_JSON", "")
expected_count = os.environ.get("EXPECTED_GPU_COUNT", "")
expected_indices_raw = os.environ.get("EXPECTED_GPU_INDICES_JSON", "")
expected_product_raw = os.environ.get("EXPECTED_GPU_PRODUCT_REGEX", "")
if (
    not endpoint
    or not required_raw
    or not expected_count
    or not expected_indices_raw
    or not expected_product_raw
):
    finish("Inconclusive", "InputMissing", {}, 2)

try:
    required = json.loads(required_raw)
    expected_gpu_count = int(expected_count)
    expected_indices_list = json.loads(expected_indices_raw)
    expected_indices = set(expected_indices_list)
    expected_product = re.compile(expected_product_raw)
    if (
        not isinstance(required, list)
        or not required
        or not all(isinstance(value, str) and re.fullmatch(r"[A-Za-z_:][A-Za-z0-9_:]*", value) for value in required)
        or expected_gpu_count < 1
        or not isinstance(expected_indices_list, list)
        or len(expected_indices_list) != expected_gpu_count
        or len(expected_indices) != expected_gpu_count
        or any(
            not isinstance(value, int)
            or isinstance(value, bool)
            or value < 0
            for value in expected_indices
        )
    ):
        raise ValueError("invalid telemetry policy")
except (ValueError, json.JSONDecodeError, re.error) as error:
    finish("Inconclusive", "InvalidInput", {"error": str(error)}, 2)

nvidia_smi = shutil.which("nvidia-smi")
if nvidia_smi is None:
    finish("Inconclusive", "GPUInventoryUnavailable", {}, 2)
try:
    inventory_process = subprocess.run(
        [
            nvidia_smi,
            "--query-gpu=index,uuid,name",
            "--format=csv,noheader,nounits",
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
except (OSError, subprocess.SubprocessError) as error:
    finish("Inconclusive", "GPUInventoryUnavailable", {"error": str(error)}, 2)
if inventory_process.returncode != 0:
    finish(
        "Inconclusive",
        "GPUInventoryUnavailable",
        {"exitCode": inventory_process.returncode},
        2,
    )
inventory = {}
for row in csv.reader(inventory_process.stdout.splitlines()):
    values = [value.strip() for value in row]
    if len(values) != 3 or not values[0].isdigit():
        finish("Inconclusive", "GPUInventoryInvalid", {}, 2)
    index = int(values[0])
    uuid, product = values[1:]
    if (
        index in inventory
        or re.fullmatch(
            r"GPU-[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-"
            r"[0-9a-fA-F]{4}-[0-9a-fA-F]{12}",
            uuid,
        )
        is None
        or expected_product.fullmatch(product) is None
    ):
        finish("Fail", "GPUInventoryMismatch", {}, 1)
    inventory[index] = (uuid, product)
if set(inventory) != expected_indices:
    finish("Fail", "GPUInventoryMismatch", {}, 1)

def fetch_metrics(url, timeout=30):
    with urllib.request.urlopen(url, timeout=timeout) as response:
        if response.status != 200:
            raise ValueError(f"unexpected HTTP status {response.status}")
        return response.read(4 * 1024 * 1024 + 1)


def discover_local_dcgm_metrics(configured_url, expected_uuid):
    parsed = urllib.parse.urlsplit(configured_url)
    if parsed.hostname not in ("127.0.0.1", "localhost"):
        return None
    route_path = pathlib.Path("/proc/net/route")
    if not route_path.is_file():
        return None
    port = parsed.port or (443 if parsed.scheme == "https" else 80)
    path = parsed.path or "/metrics"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    candidates = []
    for line in route_path.read_text(encoding="utf-8", errors="ignore").splitlines()[1:]:
        fields = line.split()
        if len(fields) < 8:
            continue
        dest_hex, gw_hex, flags_hex, mask_hex = fields[1], fields[2], fields[3], fields[7]
        if mask_hex.upper() != "FFFFFFFF" or gw_hex != "00000000":
            continue
        try:
            flags = int(flags_hex, 16)
            ip = socket.inet_ntoa(struct.pack("<L", int(dest_hex, 16)))
        except (ValueError, OSError, struct.error):
            continue
        if (flags & 1) == 0 or ip.startswith("127.") or ip == "0.0.0.0":
            continue
        candidates.append(ip)
    arp_path = pathlib.Path("/proc/net/arp")
    if arp_path.is_file():
        for line in arp_path.read_text(encoding="utf-8", errors="ignore").splitlines()[1:]:
            fields = line.split()
            if len(fields) < 4:
                continue
            ip = fields[0]
            if ip.startswith("127.") or ip == "0.0.0.0":
                continue
            candidates.append(ip)
    expected_uuid_bytes = expected_uuid.encode("ascii")
    for ip in dict.fromkeys(candidates):
        candidate_url = f"{parsed.scheme}://{ip}:{port}{path}"
        try:
            data = fetch_metrics(candidate_url, timeout=2)
        except (OSError, urllib.error.URLError, ValueError):
            continue
        if expected_uuid_bytes in data:
            return data
    return None


content = None
try:
    content = fetch_metrics(endpoint, timeout=30)
except (OSError, urllib.error.URLError, ValueError) as error:
    if os.environ.get("DCGM_METRICS_AUTO_DISCOVER", "1") != "0":
        sample_uuid = next(iter(inventory.values()))[0]
        content = discover_local_dcgm_metrics(endpoint, sample_uuid)
    if content is None:
        finish("Inconclusive", "TelemetryEndpointUnavailable", {"error": str(error)}, 2)

if len(content) > 4 * 1024 * 1024:
    finish("Inconclusive", "TelemetryEvidenceTooLarge", {}, 2)

text = content.decode("utf-8", errors="strict")
series = {name: {} for name in required}
sample_pattern = re.compile(
    r'^([A-Za-z_:][A-Za-z0-9_:]*)\{([^}]*)\}\s+(\S+)(?:\s+([0-9]+))?$'
)
label_pattern = re.compile(
    r'(?:^|,)([A-Za-z_][A-Za-z0-9_]*)=("(?:[^"\\]|\\.)*")'
)
for line in text.splitlines():
    match = sample_pattern.fullmatch(line)
    if match is None or match.group(1) not in series:
        continue
    label_matches = list(label_pattern.finditer(match.group(2)))
    if (
        not label_matches
        or ",".join(
            f"{item.group(1)}={item.group(2)}"
            for item in label_matches
        )
        != match.group(2)
    ):
        finish("Fail", "TelemetryLabelSetInvalid", {}, 1)
    try:
        labels = {
            item.group(1): json.loads(item.group(2))
            for item in label_matches
        }
        gpu = int(labels["gpu"])
        value = float(match.group(3))
    except (KeyError, TypeError, ValueError, json.JSONDecodeError):
        finish("Fail", "TelemetrySampleInvalid", {}, 1)
    has_hostname = "hostname" in labels
    hostname = labels.get("hostname", "")
    if (
        str(gpu) != labels["gpu"]
        or not math.isfinite(value)
        or gpu not in expected_indices
        or labels.get("UUID") != inventory[gpu][0]
        or labels.get("modelName") != inventory[gpu][1]
        or (has_hostname and not hostname)
    ):
        finish("Fail", "TelemetryGPUIdentityMismatch", {}, 1)
    record = (labels["UUID"], labels["modelName"], hostname, value)
    if gpu in series[match.group(1)]:
        finish("Fail", "TelemetrySeriesDuplicate", {}, 1)
    series[match.group(1)][gpu] = record

counts = {name: len(values) for name, values in series.items()}
hosts = {
    record[2]
    for metric in series.values()
    for record in metric.values()
    if record[2]
}
missing_hostnames = sum(
    1
    for metric in series.values()
    for record in metric.values()
    if not record[2]
)
uuid_sets = {
    tuple(sorted(record[0] for record in metric.values()))
    for metric in series.values()
    if metric
}
measurements = {
    "requiredMetricFamilies": len(required),
    "completeMetricFamilies": sum(value == expected_gpu_count for value in counts.values()),
    "seriesPerMetric": counts,
    "gpuIndices": sorted(expected_indices),
    "gpuModel": next(iter(inventory.values()))[1],
    "telemetryHostCount": len(hosts),
    "telemetryInventoryDigest": (
        "sha256:"
        + hashlib.sha256(
            b"\0".join(
                inventory[index][0].encode("ascii")
                for index in sorted(inventory)
            )
        ).hexdigest()
    ),
}
if hosts and missing_hostnames:
    finish("Fail", "TelemetryGPUIdentityMismatch", measurements, 1)
if (
    any(set(values) != expected_indices for values in series.values())
    or len(hosts) > 1
    or len(uuid_sets) != 1
):
    finish("Fail", "TelemetryCoverageIncomplete", measurements, 1)

finish("Pass", "TelemetryCoverageSatisfied", measurements, 0)
PY
