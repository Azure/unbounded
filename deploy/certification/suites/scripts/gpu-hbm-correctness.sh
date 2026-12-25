#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
set -Eeuo pipefail
umask 077

if [[ $# -eq 1 && "$1" == --describe ]]; then
  cat <<'DESCRIPTION'
Purpose: write and verify deterministic byte patterns across a bounded fraction of every assigned GPU's HBM.
Required inputs:
  EXPECTED_GPU_COUNT, EXPECTED_GPU_PRODUCT_REGEX, GPU_DEVICES,
  HBM_MEMORY_FRACTION, HBM_CHUNK_MIB, HBM_VERIFY_BLOCK_MIB, HBM_RESERVE_MIB,
  HBM_MINIMUM_TESTED_BYTES_PER_GPU, HBM_ITERATIONS.
The test retains all allocations concurrently, then fills and verifies every chunk on every GPU.
CUDA, allocation, or observation failures are Inconclusive; count, product, minimum
coverage, or pattern mismatches Fail.
DESCRIPTION
  exit 0
fi

exec python3 - "$@" <<'PY'
import decimal
import json
import os
import pathlib
import re
import sys


class Stop(Exception):
    def __init__(self, verdict, reason, detail):
        super().__init__(detail)
        self.verdict = verdict
        self.reason = reason
        self.detail = detail


def required(name):
    value = os.environ.get(name, "")
    if not value.strip():
        raise Stop("Inconclusive", "InputMissing", name)
    return value


def integer(name, minimum=1, maximum=None):
    value = required(name)
    if not re.fullmatch(r"[0-9]+", value):
        raise Stop("Inconclusive", "InvalidInput", name + " must be an integer")
    parsed = int(value)
    if parsed < minimum or (maximum is not None and parsed > maximum):
        raise Stop("Inconclusive", "InvalidInput", name + " is out of range")
    return parsed


def fraction(name):
    try:
        value = decimal.Decimal(required(name))
    except decimal.InvalidOperation as exc:
        raise Stop("Inconclusive", "InvalidInput", name + " must be decimal") from exc
    if not value.is_finite() or value <= 0 or value > decimal.Decimal("0.90"):
        raise Stop("Inconclusive", "InvalidInput", name + " must be in (0,0.90]")
    return value


def publish(results, verdict, reason, measurements):
    measurements = {
        "scriptResult": verdict,
        **measurements,
    }
    results.joinpath("measurements.txt").write_text(
        json.dumps(measurements, sort_keys=True, separators=(",", ":")) + "\n"
    )
    results.joinpath("reason").write_text(reason)
    results.joinpath("verdict").write_text(verdict)


results = pathlib.Path(os.environ.get("CERTIFICATION_RESULTS_DIR", "/results"))
if not results.is_absolute() or results.is_symlink():
    print("Unsafe results path", file=sys.stderr)
    sys.exit(2)
results.mkdir(parents=True, exist_ok=True)

verdict = "Inconclusive"
reason = "DiagnosticNotCompleted"
measurements = {"error": "HBM correctness did not complete."}
exit_code = 2
allocations = {}

try:
    expected_count = integer("EXPECTED_GPU_COUNT", maximum=16)
    devices = required("GPU_DEVICES").split(",")
    if (
        len(devices) != expected_count
        or len(set(devices)) != expected_count
        or any(not re.fullmatch(r"[0-9]+", device) for device in devices)
    ):
        raise Stop(
            "Inconclusive",
            "InvalidInput",
            "GPU_DEVICES must contain the expected number of unique ordinals",
        )
    devices = [int(device) for device in devices]
    product_text = required("EXPECTED_GPU_PRODUCT_REGEX")
    try:
        product = re.compile(product_text)
    except re.error as exc:
        raise Stop(
            "Inconclusive",
            "InvalidInput",
            "EXPECTED_GPU_PRODUCT_REGEX is invalid",
        ) from exc
    memory_fraction = fraction("HBM_MEMORY_FRACTION")
    chunk_bytes = integer("HBM_CHUNK_MIB", maximum=65536) * 1024 * 1024
    verify_block_bytes = (
        integer("HBM_VERIFY_BLOCK_MIB", maximum=4096) * 1024 * 1024
    )
    if verify_block_bytes > chunk_bytes:
        raise Stop(
            "Inconclusive",
            "InvalidInput",
            "HBM_VERIFY_BLOCK_MIB must not exceed HBM_CHUNK_MIB",
        )
    reserve_bytes = integer("HBM_RESERVE_MIB", maximum=65536) * 1024 * 1024
    minimum_bytes = integer("HBM_MINIMUM_TESTED_BYTES_PER_GPU")
    iterations = integer("HBM_ITERATIONS", maximum=16)

    try:
        import torch
    except (ImportError, OSError) as exc:
        raise Stop("Inconclusive", "TorchUnavailable", str(exc)) from exc

    try:
        if not torch.cuda.is_available():
            raise Stop("Inconclusive", "CUDAUnavailable", "torch.cuda is unavailable")
        observed_count = torch.cuda.device_count()
    except Stop:
        raise
    except Exception as exc:
        raise Stop("Inconclusive", "CUDAObservationFailed", str(exc)) from exc
    if observed_count != expected_count:
        raise Stop(
            "Fail",
            "UnexpectedGPUCount",
            f"expected={expected_count} observed={observed_count}",
        )

    tested_bytes = {}
    product_names = {}
    for device in devices:
        try:
            name = torch.cuda.get_device_name(device)
            free_bytes, _total_bytes = torch.cuda.mem_get_info(device)
        except Exception as exc:
            raise Stop(
                "Inconclusive",
                "GPUObservationFailed",
                f"device={device}: {exc}",
            ) from exc
        product_names[str(device)] = name
        if product.fullmatch(name) is None:
            raise Stop(
                "Fail",
                "GPUProductMismatch",
                f"device={device} product={name}",
            )
        target_bytes = min(
            int(decimal.Decimal(free_bytes) * memory_fraction),
            free_bytes - reserve_bytes,
        )
        if target_bytes < minimum_bytes:
            raise Stop(
                "Fail",
                "HBMCoverageBelowMinimum",
                f"device={device} target={target_bytes} minimum={minimum_bytes}",
            )
        chunks = []
        remaining = target_bytes
        try:
            while remaining > 0:
                size = min(chunk_bytes, remaining)
                chunks.append(
                    torch.empty(size, dtype=torch.uint8, device=f"cuda:{device}")
                )
                remaining -= size
        except Exception as exc:
            raise Stop(
                "Inconclusive",
                "HBMAllocationFailed",
                f"device={device} allocated={target_bytes - remaining}: {exc}",
            ) from exc
        allocations[device] = chunks
        tested_bytes[str(device)] = target_bytes

    mismatch_count = 0
    pattern_passes = 0
    try:
        for iteration in range(iterations):
            for device, chunks in allocations.items():
                for chunk_index, chunk in enumerate(chunks):
                    pattern = (device * 37 + chunk_index * 17 + iteration * 13) % 256
                    chunk.fill_(pattern)
            for device in devices:
                torch.cuda.synchronize(device)
            for device, chunks in allocations.items():
                for chunk_index, chunk in enumerate(chunks):
                    pattern = (device * 37 + chunk_index * 17 + iteration * 13) % 256
                    chunk_mismatches = 0
                    for offset in range(0, chunk.numel(), verify_block_bytes):
                        block = chunk[offset : offset + verify_block_bytes]
                        chunk_mismatches += int(
                            torch.count_nonzero(block != pattern).item()
                        )
                    mismatch_count += chunk_mismatches
                    if chunk_mismatches == 0:
                        pattern_passes += 1
            for device in devices:
                torch.cuda.synchronize(device)
    except Exception as exc:
        raise Stop("Inconclusive", "HBMVerificationFailed", str(exc)) from exc

    measurements = {
        "hbmGpuCount": expected_count,
        "hbmIterations": iterations,
        "hbmMismatchCount": mismatch_count,
        "hbmPatternPasses": pattern_passes,
        "hbmTestedBytesPerGpuMinimum": min(tested_bytes.values()),
        "hbmTestedBytesTotal": sum(tested_bytes.values()),
        "products": product_names,
        "testedBytes": tested_bytes,
    }
    if mismatch_count:
        verdict = "Fail"
        reason = "HBMPatternMismatch"
        exit_code = 1
    else:
        verdict = "Pass"
        reason = "HBMCorrectnessSatisfied"
        exit_code = 0
except Stop as exc:
    verdict = exc.verdict
    reason = exc.reason
    measurements = {"diagnosticMessage": exc.detail, "error": exc.detail}
    exit_code = 1 if verdict == "Fail" else 2
except (OSError, ValueError, TypeError, OverflowError) as exc:
    verdict = "Inconclusive"
    reason = "ObservationOrInputError"
    detail = f"{type(exc).__name__}: {exc}"
    measurements = {"diagnosticMessage": detail, "error": detail}
    exit_code = 2
finally:
    allocations.clear()
    try:
        if "torch" in locals() and torch.cuda.is_available():
            torch.cuda.empty_cache()
    except Exception:
        pass
    publish(results, verdict, reason, measurements)

sys.exit(exit_code)
PY
