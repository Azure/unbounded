#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""Read-only Linux Racer context-switch sampling. No tracing or host changes."""

import argparse
from collections import Counter
from dataclasses import dataclass
import errno
import json
import math
import os
from pathlib import Path
import sys
import time

MAX_THREADS = 16_384
MAX_IDENTITIES = 65_536
MAX_SAMPLES = 3_600
MAX_FILE_BYTES = 64 * 1024
DIRECTORY_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC
GONE_ERRORS = {errno.ENOENT, errno.ESRCH}
SWITCH_FIELDS = ("voluntary_ctxt_switches", "nonvoluntary_ctxt_switches")


class MeasurementError(Exception):
    """Fixed error codes, never raw proc contents or environment values."""


@dataclass(frozen=True)
class Identity:
    tid: int
    start_ticks: int


@dataclass(frozen=True)
class Thread:
    identity: Identity
    voluntary: int
    involuntary: int


@dataclass
class Snapshot:
    timestamp: float
    threads: dict
    issues: Counter


def read_at(directory, name):
    fd = os.open(name, os.O_RDONLY | os.O_CLOEXEC, dir_fd=directory)
    with os.fdopen(fd, "rb") as source:
        content = source.read(MAX_FILE_BYTES + 1)
    if len(content) > MAX_FILE_BYTES:
        raise MeasurementError("proc_file_too_large")
    # comm can contain arbitrary bytes; it is neither decoded nor exported.
    return content


def parse_stat(content):
    try:
        prefix, fields = content.rsplit(b")", 1)
        pid_text, _comm = prefix.split(b" (", 1)
        tid = int(pid_text)
        fields = fields.split()
        state = fields[0]
        start = int(fields[19])  # Field 22; the suffix starts at field 3.
        if tid <= 0 or start < 0 or len(state) != 1:
            raise ValueError
        return Identity(tid, start), state
    except (ValueError, IndexError):
        raise MeasurementError("malformed_stat") from None


def parse_status(content, fields):
    values = {}
    try:
        for line in content.splitlines():
            key, separator, value = line.partition(b":")
            name = key.decode("ascii", errors="replace")
            if separator and name in fields:
                if name in values:
                    raise ValueError
                values[name] = int(value.strip())
                if values[name] < 0:
                    raise ValueError
        if values.keys() != set(fields):
            raise ValueError
    except ValueError:
        raise MeasurementError("unavailable_status_fields") from None
    return values


def os_error(error):
    if error.errno in GONE_ERRORS:
        return "process_gone"
    if error.errno in (errno.EACCES, errno.EPERM):
        return "permission_denied"
    return "proc_read_error"


class ProcReader:
    def __init__(self, pid, root=Path("/proc"), clock=time.monotonic):
        self.pid = pid
        self.root = root
        self.clock = clock
        self.fd = None
        self.identity = None

    def __enter__(self):
        try:
            # Keep the original proc inode pinned; never follow a reused PID.
            self.fd = os.open(self.root / str(self.pid), DIRECTORY_FLAGS)
            self.identity = self.check_process()
            status = parse_status(read_at(self.fd, "status"), ("Pid", "Tgid"))
            if status != {"Pid": self.pid, "Tgid": self.pid}:
                raise MeasurementError("pid_is_not_process_leader")
            return self
        except OSError as error:
            self.close()
            raise MeasurementError(os_error(error)) from None
        except MeasurementError:
            self.close()
            raise

    def close(self):
        if self.fd is not None:
            os.close(self.fd)
            self.fd = None

    def __exit__(self, *_args):
        self.close()

    def check_process(self):
        identity, state = parse_stat(read_at(self.fd, "stat"))
        if identity.tid != self.pid or (self.identity is not None and identity != self.identity):
            raise MeasurementError("process_identity_changed")
        if state in (b"Z", b"X", b"x"):
            raise MeasurementError("process_gone")
        return identity

    def read_thread(self, tasks, tid):
        fd = os.open(str(tid), DIRECTORY_FLAGS, dir_fd=tasks)
        try:
            before, state = parse_stat(read_at(fd, "stat"))
            status = parse_status(read_at(fd, "status"), ("Pid", "Tgid", *SWITCH_FIELDS))
            after, final_state = parse_stat(read_at(fd, "stat"))
        finally:
            os.close(fd)
        if before != after or before.tid != tid:
            raise MeasurementError("thread_identity_changed")
        if state in (b"Z", b"X", b"x") or final_state in (b"Z", b"X", b"x"):
            raise MeasurementError("thread_gone")
        if status["Pid"] != tid or status["Tgid"] != self.pid:
            raise MeasurementError("thread_identity_changed")
        return Thread(before, status[SWITCH_FIELDS[0]], status[SWITCH_FIELDS[1]])

    def snapshot(self):
        try:
            self.check_process()
            threads = {}
            issues = Counter()
            tasks = os.open("task", DIRECTORY_FLAGS, dir_fd=self.fd)
            try:
                tids = [int(name) for name in os.listdir(tasks) if name.isdecimal()]
                if len(tids) > MAX_THREADS:
                    raise MeasurementError("thread_limit_exceeded")
                for tid in sorted(tids):
                    try:
                        thread = self.read_thread(tasks, tid)
                        threads[thread.identity] = thread
                    except OSError as error:
                        code = "thread_gone" if error.errno in GONE_ERRORS else os_error(error)
                        issues[code] += 1
                    except MeasurementError as error:
                        issues[str(error)] += 1
            finally:
                os.close(tasks)
            self.check_process()
            return Snapshot(self.clock(), threads, issues)
        except OSError as error:
            raise MeasurementError(os_error(error)) from None


def metric(count, elapsed, pages):
    return {
        "count": count,
        "per_second": count / elapsed if count is not None and elapsed > 0 else None,
        "per_million_pages": count * 1_000_000 / pages if count is not None and pages else None,
    }


class Measurement:
    def __init__(self, initial):
        self.initial = self.previous = initial
        self.snapshots = 1
        self.threads = {}
        self.issues = Counter(initial.issues)
        self.coverage = Counter(added_thread_observations=0, removed_thread_observations=0,
                                counter_reset_intervals=0, matched_thread_intervals=0)

    def add(self, current):
        if current.timestamp <= self.previous.timestamp:
            raise MeasurementError("non_increasing_sample_time")
        old, new = self.previous.threads, current.threads
        if len(self.threads.keys() | old.keys() | new.keys()) > MAX_IDENTITIES:
            raise MeasurementError("thread_identity_limit_exceeded")
        self.coverage["added_thread_observations"] += len(new.keys() - old.keys())
        self.coverage["removed_thread_observations"] += len(old.keys() - new.keys())
        for identity in old.keys() & new.keys():
            before, after = old[identity], new[identity]
            voluntary = after.voluntary - before.voluntary
            involuntary = after.involuntary - before.involuntary
            if voluntary < 0 or involuntary < 0:
                self.coverage["counter_reset_intervals"] += 1
                continue
            row = self.threads.setdefault(identity, Counter(voluntary=0, involuntary=0,
                                                           matched_intervals=0))
            row.update(voluntary=voluntary, involuntary=involuntary, matched_intervals=1)
            self.coverage["matched_thread_intervals"] += 1
        self.issues.update(current.issues)
        self.previous = current
        self.snapshots += 1

    def report(self, pid, duration, interval, page_delta, error=None):
        elapsed = self.previous.timestamp - self.initial.timestamp
        normalization_reason = None
        if error:
            normalization_reason = "incomplete_measurement_window"
        elif page_delta is None:
            normalization_reason = "page_delta_not_supplied"
        elif page_delta == 0:
            normalization_reason = "zero_page_delta"
        pages = page_delta if normalization_reason is None else None
        rows = []
        for identity, counters in sorted(self.threads.items(), key=lambda item: (item[0].tid, item[0].start_ticks)):
            rows.append({"tid": identity.tid, "start_time_ticks": identity.start_ticks,
                         "matched_intervals": counters["matched_intervals"],
                         "voluntary": metric(counters["voluntary"], elapsed, pages),
                         "involuntary": metric(counters["involuntary"], elapsed, pages)})
        partial = (bool(self.issues) or not rows or any(self.coverage[key] for key in (
            "added_thread_observations", "removed_thread_observations", "counter_reset_intervals")))
        return {
            "schema_version": 1,
            "status": "error" if error else "partial" if partial else "ok",
            "error": error,
            "pid": pid,
            "requested_duration_seconds": duration,
            "sample_interval_seconds": interval,
            "elapsed_seconds": elapsed,
            "snapshots": self.snapshots,
            "page_delta": page_delta,
            "normalization_unavailable_reason": normalization_reason,
            "coverage": dict(self.coverage, initial_threads=len(self.initial.threads),
                             final_threads=len(self.previous.threads), thread_sample_issues=dict(self.issues)),
            "observed_context_switches": {
                name: metric(sum(row[name]["count"] for row in rows) if rows else None, elapsed, pages)
                for name in ("voluntary", "involuntary")
            },
            "threads": rows,
            "scope": "Sum of nondecreasing counters for identical threads in adjacent snapshots only; "
                     "not an exact whole-process total. Snapshots are not atomic; short-lived threads "
                     "and switches outside matched intervals can be missed. Rates use the full observed window.",
            "unavailable_metrics": {
                "whole_process_context_switches": {"value": None, "reason": "thread_lifetimes_not_fully_observed"},
                "eventfd_writes": {"value": None, "reason": "requires_explicit_tracing"},
                "io_wq_context_switches": {"value": None, "reason": "no_kernel_worker_ownership_evidence"},
                "io_wq_reason": {"value": None, "reason": "requires_request_correlated_kernel_tracing"},
                "runqueue_delay": {"value": None, "reason": "not_collected"},
            },
        }


def collect(reader, duration, interval, page_delta=None, clock=time.monotonic, sleep=time.sleep):
    measurement = Measurement(reader.snapshot())
    deadline = measurement.initial.timestamp + duration
    error = None
    try:
        while measurement.previous.timestamp < deadline:
            target = min(measurement.previous.timestamp + interval, deadline)
            sleep(max(0, target - clock()))
            measurement.add(reader.snapshot())
    except MeasurementError as failure:
        error = str(failure)
    except KeyboardInterrupt:
        error = "interrupted"
    return measurement.report(reader.pid, duration, interval, page_delta, error)


def positive_int(value):
    try:
        number = int(value)
        if 0 < number <= 2**31 - 1:
            return number
    except ValueError:
        pass
    raise argparse.ArgumentTypeError("must be an integer from 1 to 2147483647")


def seconds(value):
    try:
        number = float(value)
        if math.isfinite(number) and 0.1 <= number <= 3600:
            return number
    except ValueError:
        pass
    raise argparse.ArgumentTypeError("must be finite seconds from 0.1 to 3600")


def pages(value):
    try:
        number = int(value)
        if 0 <= number <= 2**64 - 1:
            return number
    except ValueError:
        pass
    raise argparse.ArgumentTypeError("must be a nonnegative 64-bit integer delta (not a counter)")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pid", type=positive_int, help="Racer process leader PID in this proc/PID namespace")
    parser.add_argument("--duration", type=seconds, default=30.0, help="measurement seconds (default: 30)")
    parser.add_argument("--interval", type=seconds, default=1.0, help="seconds between snapshots (default: 1)")
    parser.add_argument("--page-delta", type=pages, help="externally measured pages during this same window")
    args = parser.parse_args(argv)
    if math.ceil(args.duration / args.interval) > MAX_SAMPLES:
        parser.error("duration / interval must not exceed 3600")
    try:
        with ProcReader(args.pid) as reader:
            result = collect(reader, args.duration, args.interval, args.page_delta)
            result["start_time_ticks"] = reader.identity.start_ticks
    except MeasurementError as error:
        result = {"schema_version": 1, "status": "error", "pid": args.pid, "error": str(error)}
    except KeyboardInterrupt:
        result = {"schema_version": 1, "status": "error", "pid": args.pid, "error": "interrupted"}
    print(json.dumps(result, indent=2, allow_nan=False))
    return 1 if result["status"] == "error" else 0


if __name__ == "__main__":
    sys.exit(main())
