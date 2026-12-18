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
import tempfile

root = pathlib.Path(sys.argv[1])


def finish(verdict, reason, measurements, status):
    root.joinpath("verdict").write_text(verdict, encoding="utf-8")
    root.joinpath("reason").write_text(reason, encoding="utf-8")
    root.joinpath("measurements.txt").write_text(
        json.dumps(measurements, sort_keys=True, separators=(",", ":")),
        encoding="utf-8",
    )
    raise SystemExit(status)


mount_path = pathlib.Path(os.environ.get("SCRATCH_CONTRACT_PATH", ""))
expected_source = os.environ.get("EXPECTED_MOUNT_SOURCE_REGEX", "")
expected_fs = os.environ.get("EXPECTED_FILESYSTEM_TYPE", "")
minimum_free = os.environ.get("MINIMUM_FREE_BYTES", "")
if not mount_path.is_absolute() or not expected_source or not expected_fs or not minimum_free:
    finish("Inconclusive", "InputMissing", {}, 2)

try:
    minimum_free_bytes = int(minimum_free)
    if minimum_free_bytes < 1:
        raise ValueError("must be positive")
    source_pattern = re.compile(expected_source)
except (ValueError, re.error) as error:
    finish("Inconclusive", "InvalidInput", {"error": str(error)}, 2)

try:
    observed = subprocess.run(
        ["findmnt", "--json", "--target", str(mount_path), "--output", "SOURCE,FSTYPE,TARGET,OPTIONS"],
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    payload = json.loads(observed.stdout)
    filesystems = payload.get("filesystems", [])
    if len(filesystems) != 1:
        raise ValueError("findmnt must return exactly one filesystem")
    filesystem = filesystems[0]
except (OSError, subprocess.SubprocessError, ValueError, json.JSONDecodeError) as error:
    finish("Inconclusive", "ScratchMountUnavailable", {"error": str(error)}, 2)

stat = mount_path.stat()
vfs = os.statvfs(mount_path)
measurements = {
    "mountSource": filesystem.get("source", ""),
    "filesystemType": filesystem.get("fstype", ""),
    "mountTarget": filesystem.get("target", ""),
    "ownerUid": stat.st_uid,
    "ownerGid": stat.st_gid,
    "mode": format(stat.st_mode & 0o7777, "04o"),
    "freeBytes": vfs.f_bavail * vfs.f_frsize,
    "nonRootWritable": False,
}

if (
    not source_pattern.fullmatch(measurements["mountSource"])
    or measurements["filesystemType"] != expected_fs
    or measurements["mountTarget"] != str(mount_path)
):
    finish("Fail", "ScratchMountMismatch", measurements, 1)

if measurements["freeBytes"] < minimum_free_bytes:
    finish("Fail", "ScratchCapacityBelowMinimum", measurements, 1)

try:
    with tempfile.NamedTemporaryFile(
        dir=mount_path,
        prefix=".certification-write-",
        delete=False,
    ) as stream:
        path = pathlib.Path(stream.name)
        stream.write(b"certification-scratch-contract\n")
        stream.flush()
        os.fsync(stream.fileno())
    path.unlink()
    measurements["nonRootWritable"] = True
except OSError as error:
    measurements["writeError"] = error.errno
    finish("Fail", "ScratchNotWritable", measurements, 1)

finish("Pass", "ScratchContractSatisfied", measurements, 0)
PY
