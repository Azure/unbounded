# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

from collections import Counter
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

SCRIPT = Path(__file__).with_name("racer-contention.py")
SPEC = importlib.util.spec_from_file_location("racer_contention", SCRIPT)
rc = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(rc)


def stat(tid=42, start=100, state="S", comm="racer"):
    return f"{tid} ({comm}) {state} ".encode() + b"0 " * 18 + str(start).encode() + b" 0\n"


def status(tid=42, voluntary=10, involuntary=2, tgid=42):
    return (f"Name:\tracer\nPid:\t{tid}\nTgid:\t{tgid}\n"
            f"voluntary_ctxt_switches:\t{voluntary}\n"
            f"nonvoluntary_ctxt_switches:\t{involuntary}\n").encode()


def thread(tid=42, start=100, voluntary=10, involuntary=2):
    identity = rc.Identity(tid, start)
    return rc.Thread(identity, voluntary, involuntary)


def snapshot(timestamp, *threads, issues=None):
    return rc.Snapshot(timestamp, {item.identity: item for item in threads}, Counter(issues or {}))


class ParseTest(unittest.TestCase):
    def test_stat_handles_spaces_parentheses_newlines_and_non_utf8_comm(self):
        content = stat(comm="racer ) (worker\n)").replace(b"worker", b"worker\xff")
        self.assertEqual((rc.Identity(42, 100), b"S"), rc.parse_stat(content))

    def test_malformed_stat_has_fixed_error_not_contents(self):
        for content in (b"secret", b"42 () S", stat(start=-1), stat().replace(b" (racer", b"racer")):
            with self.subTest(content=content), self.assertRaisesRegex(rc.MeasurementError, "^malformed_stat$"):
                rc.parse_stat(content)

    def test_status_accepts_only_requested_numeric_fields(self):
        self.assertEqual({"Pid": 42, "Tgid": 42}, rc.parse_status(status(), ("Pid", "Tgid")))
        for content in (b"", b"Pid: secret\n", b"Pid: -1\n", b"Pid: 42\nPid: 43\n"):
            with self.subTest(content=content), self.assertRaisesRegex(rc.MeasurementError, "unavailable_status_fields"):
                rc.parse_status(content, ("Pid",))


class ProcReaderTest(unittest.TestCase):
    def setUp(self):
        root = SCRIPT.resolve().parents[2] / "tmp"
        root.mkdir(exist_ok=True)
        directory = tempfile.TemporaryDirectory(dir=root, prefix="contention-test-")
        self.addCleanup(directory.cleanup)
        self.proc = Path(directory.name)
        self.pid = self.proc / "42"
        self.pid.mkdir()
        (self.pid / "stat").write_bytes(stat())
        (self.pid / "status").write_bytes(status())
        (self.pid / "task").mkdir()
        self.write_thread(42)

    def write_thread(self, tid, start=100, voluntary=10, involuntary=2):
        task = self.pid / "task" / str(tid)
        task.mkdir(exist_ok=True)
        (task / "stat").write_bytes(stat(tid, start))
        (task / "status").write_bytes(status(tid, voluntary, involuntary))

    def reader(self):
        return rc.ProcReader(42, self.proc, clock=lambda: 1.0)

    def test_reads_all_process_threads_without_reading_environment(self):
        self.write_thread(43, start=101, voluntary=99)
        (self.pid / "environ").write_bytes(b"DO_NOT_EXPORT=secret")
        (self.pid / "task" / "not-a-tid").mkdir()
        with self.reader() as reader:
            sample = reader.snapshot()
        self.assertEqual(2, len(sample.threads))
        self.assertEqual(thread(43, 101, 99), sample.threads[rc.Identity(43, 101)])
        self.assertEqual({}, sample.issues)
        self.assertEqual(1.0, sample.timestamp)
        self.assertIsNone(reader.fd)

    def test_pid_gone_at_open(self):
        with self.assertRaisesRegex(rc.MeasurementError, "^process_gone$"):
            with rc.ProcReader(99, self.proc):
                self.fail("must not open a missing process")

    def test_process_gone_or_reused_during_measurement(self):
        for content, expected in ((stat(start=101), "process_identity_changed"),
                                  (stat(state="Z"), "process_gone")):
            (self.pid / "stat").write_bytes(stat())
            with self.reader() as reader:
                (self.pid / "stat").write_bytes(content)
                with self.assertRaisesRegex(rc.MeasurementError, expected):
                    reader.snapshot()

    def test_pins_original_process_directory_not_reused_numeric_path(self):
        with self.reader() as reader:
            self.pid.rename(self.proc / "old-process")
            self.pid.mkdir()
            (self.pid / "stat").write_bytes(stat(start=999))
            self.assertEqual({rc.Identity(42, 100)}, reader.snapshot().threads.keys())
            (self.proc / "old-process" / "stat").unlink()
            with self.assertRaisesRegex(rc.MeasurementError, "process_gone"):
                reader.snapshot()

    def test_refuses_a_nonleader_tid(self):
        (self.pid / "status").write_bytes(status(tgid=41))
        with self.assertRaisesRegex(rc.MeasurementError, "pid_is_not_process_leader"):
            with self.reader():
                self.fail("must require the process leader")

    def test_pins_thread_directory_during_a_tid_path_replacement(self):
        with self.reader() as reader:
            original = rc.read_at
            replaced = False

            def replace(directory, name):
                nonlocal replaced
                if name == "status" and directory != reader.fd and not replaced:
                    replaced = True
                    (self.pid / "task" / "42").rename(self.pid / "task" / "old-thread")
                    self.write_thread(42, start=999, voluntary=999)
                return original(directory, name)

            with mock.patch.object(rc, "read_at", side_effect=replace):
                sample = reader.snapshot()
        self.assertEqual({rc.Identity(42, 100): thread()}, sample.threads)
        self.assertEqual({}, sample.issues)

    def test_process_identity_checked_after_scan(self):
        with self.reader() as reader:
            original = reader.read_thread

            def replace(*args):
                result = original(*args)
                (self.pid / "stat").write_bytes(stat(start=200))
                return result

            with mock.patch.object(reader, "read_thread", side_effect=replace):
                with self.assertRaisesRegex(rc.MeasurementError, "process_identity_changed"):
                    reader.snapshot()

    def test_thread_disappears_or_is_denied_without_losing_other_threads(self):
        self.write_thread(43)
        for error, code in ((FileNotFoundError(2, "private"), "thread_gone"),
                            (PermissionError(13, "private"), "permission_denied"),
                            (rc.MeasurementError("thread_identity_changed"), "thread_identity_changed")):
            with self.subTest(code=code), self.reader() as reader:
                original = reader.read_thread

                def read_thread(tasks, tid):
                    if tid == 43:
                        raise error
                    return original(tasks, tid)

                with mock.patch.object(reader, "read_thread", side_effect=read_thread):
                    sample = reader.snapshot()
                self.assertEqual({rc.Identity(42, 100)}, sample.threads.keys())
                self.assertEqual({code: 1}, sample.issues)

    def test_thread_stat_and_status_are_cross_checked(self):
        with self.reader() as reader:
            original = rc.read_at
            saw_status = False

            def changed(directory, name):
                nonlocal saw_status
                if name == "status":
                    saw_status = True
                if name == "stat" and saw_status and directory != reader.fd:
                    return stat(start=999)
                return original(directory, name)

            with mock.patch.object(rc, "read_at", side_effect=changed):
                sample = reader.snapshot()
        self.assertEqual({}, sample.threads)
        self.assertEqual({"thread_identity_changed": 1}, sample.issues)

    def test_thread_tgid_mismatch_and_missing_counters_are_unavailable(self):
        for content in (status(tgid=99), b"Pid: 42\nTgid: 42\n"):
            with self.subTest(content=content), self.reader() as reader:
                (self.pid / "task" / "42" / "status").write_bytes(content)
                sample = reader.snapshot()
                self.assertEqual({}, sample.threads)
                self.assertEqual(1, sum(sample.issues.values()))

    def test_bounded_thread_and_file_sizes(self):
        with self.reader() as reader:
            with mock.patch.object(rc, "MAX_THREADS", 0):
                with self.assertRaisesRegex(rc.MeasurementError, "thread_limit_exceeded"):
                    reader.snapshot()
            with mock.patch.object(rc, "MAX_FILE_BYTES", 1):
                with self.assertRaisesRegex(rc.MeasurementError, "proc_file_too_large"):
                    reader.snapshot()

    def test_permission_error_and_failed_enter_close_fd(self):
        with mock.patch.object(rc.os, "open", side_effect=PermissionError(13, "secret")):
            with self.assertRaisesRegex(rc.MeasurementError, "^permission_denied$"):
                self.reader().__enter__()
        (self.pid / "status").write_bytes(b"invalid")
        reader = self.reader()
        with self.assertRaises(rc.MeasurementError):
            reader.__enter__()
        self.assertIsNone(reader.fd)


class MeasurementTest(unittest.TestCase):
    def report(self, initial, final, pages=None):
        measurement = rc.Measurement(initial)
        measurement.add(final)
        return measurement.report(42, 2, 1, pages)

    def test_success_and_page_normalization(self):
        result = self.report(snapshot(10, thread(), thread(43)),
                             snapshot(12, thread(voluntary=16, involuntary=4), thread(43, voluntary=14)), 2_000)
        self.assertEqual("ok", result["status"])
        self.assertEqual({"count": 10, "per_second": 5, "per_million_pages": 5_000},
                         result["observed_context_switches"]["voluntary"])
        self.assertEqual(2, result["observed_context_switches"]["involuntary"]["count"])
        self.assertEqual(2, len(result["threads"]))
        self.assertEqual(2, result["coverage"]["matched_thread_intervals"])
        self.assertIsNone(result["unavailable_metrics"]["eventfd_writes"]["value"])

    def test_zero_is_observed_only_with_matching_counters(self):
        result = self.report(snapshot(0, thread()), snapshot(1, thread()), 0)
        self.assertEqual(0, result["observed_context_switches"]["voluntary"]["count"])
        self.assertIsNone(result["observed_context_switches"]["voluntary"]["per_million_pages"])
        self.assertEqual("zero_page_delta", result["normalization_unavailable_reason"])
        result = self.report(snapshot(0), snapshot(1))
        self.assertEqual("partial", result["status"])
        self.assertIsNone(result["observed_context_switches"]["voluntary"]["count"])
        self.assertEqual("page_delta_not_supplied", result["normalization_unavailable_reason"])

    def test_birth_death_and_tid_reuse_do_not_import_lifetime_counters(self):
        result = self.report(snapshot(0, thread(), thread(43)),
                             snapshot(1, thread(start=200, voluntary=1000), thread(44)))
        self.assertEqual("partial", result["status"])
        self.assertEqual(2, result["coverage"]["added_thread_observations"])
        self.assertEqual(2, result["coverage"]["removed_thread_observations"])
        self.assertIsNone(result["observed_context_switches"]["voluntary"]["count"])

    def test_counter_reset_discards_both_counters_and_rebaselines(self):
        measurement = rc.Measurement(snapshot(0, thread()))
        measurement.add(snapshot(1, thread(voluntary=1, involuntary=50)))
        measurement.add(snapshot(2, thread(voluntary=3, involuntary=52)))
        result = measurement.report(42, 2, 1, None)
        self.assertEqual("partial", result["status"])
        self.assertEqual(1, result["coverage"]["counter_reset_intervals"])
        self.assertEqual(2, result["observed_context_switches"]["voluntary"]["count"])
        self.assertEqual(2, result["observed_context_switches"]["involuntary"]["count"])

    def test_missing_sample_is_not_bridged(self):
        measurement = rc.Measurement(snapshot(0, thread()))
        measurement.add(snapshot(1, issues={"permission_denied": 1}))
        measurement.add(snapshot(2, thread(voluntary=999)))
        result = measurement.report(42, 2, 1, None)
        self.assertEqual("partial", result["status"])
        self.assertIsNone(result["observed_context_switches"]["voluntary"]["count"])
        self.assertEqual({"permission_denied": 1}, result["coverage"]["thread_sample_issues"])

    def test_invalid_time_and_identity_limit(self):
        measurement = rc.Measurement(snapshot(1, thread()))
        with self.assertRaisesRegex(rc.MeasurementError, "non_increasing_sample_time"):
            measurement.add(snapshot(1, thread()))
        with mock.patch.object(rc, "MAX_IDENTITIES", 0):
            with self.assertRaisesRegex(rc.MeasurementError, "thread_identity_limit_exceeded"):
                measurement.add(snapshot(2, thread()))

    def test_collection_uses_actual_elapsed_and_preserves_partial_on_process_exit(self):
        reader = mock.Mock(pid=42)
        reader.snapshot.side_effect = [snapshot(0, thread()), snapshot(1.25, thread(voluntary=15)),
                                       rc.MeasurementError("process_gone")]
        sleep = mock.Mock()
        result = rc.collect(reader, 2, 1, 100, clock=lambda: 0.5, sleep=sleep)
        self.assertEqual("error", result["status"])
        self.assertEqual("process_gone", result["error"])
        self.assertEqual(1.25, result["elapsed_seconds"])
        self.assertEqual(4, result["observed_context_switches"]["voluntary"]["per_second"])
        self.assertIsNone(result["observed_context_switches"]["voluntary"]["per_million_pages"])
        self.assertEqual("incomplete_measurement_window", result["normalization_unavailable_reason"])
        self.assertEqual([mock.call(0.5), mock.call(1.5)], sleep.call_args_list)

    def test_interval_larger_than_duration_and_collection_overhead(self):
        reader = mock.Mock(pid=42)
        reader.snapshot.side_effect = [snapshot(0, thread()), snapshot(0.3, thread(voluntary=13))]
        sleep = mock.Mock()
        result = rc.collect(reader, 0.1, 1, clock=lambda: 0, sleep=sleep)
        sleep.assert_called_once_with(0.1)
        self.assertEqual(0.3, result["elapsed_seconds"])
        self.assertEqual(10, result["observed_context_switches"]["voluntary"]["per_second"])

    def test_interruption_preserves_completed_intervals(self):
        reader = mock.Mock(pid=42)
        reader.snapshot.side_effect = [snapshot(0, thread()), snapshot(1, thread(voluntary=11)),
                                       KeyboardInterrupt()]
        result = rc.collect(reader, 2, 1, 100, clock=lambda: 0, sleep=mock.Mock())
        self.assertEqual("interrupted", result["error"])
        self.assertEqual(1, result["observed_context_switches"]["voluntary"]["count"])
        self.assertIsNone(result["observed_context_switches"]["voluntary"]["per_million_pages"])


class CliTest(unittest.TestCase):
    def test_invalid_inputs(self):
        inputs = [["0"], ["-1"], ["42", "--duration", "nan"], ["42", "--interval", "inf"],
                  ["42", "--duration", "0"], ["42", "--duration", "3601"],
                  ["42", "--duration", "3600", "--interval", "0.1"],
                  ["42", "--page-delta", "-1"], ["42", "--page-delta", "1.5"],
                  ["42", "--page-delta", str(2**64)]]
        for argv in inputs:
            with self.subTest(argv=argv), contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as failure:
                    rc.main(argv)
                self.assertEqual(2, failure.exception.code)

    def test_missing_process_emits_json_without_raw_errors(self):
        with mock.patch.object(rc, "ProcReader", side_effect=rc.MeasurementError("process_gone")):
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                self.assertEqual(1, rc.main(["42"]))
        self.assertEqual({"schema_version": 1, "status": "error", "pid": 42, "error": "process_gone"},
                         json.loads(output.getvalue()))

    def test_real_proc_read_only_smoke(self):
        if not Path("/proc/self/task").is_dir():
            self.skipTest("Linux proc task counters unavailable")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            code = rc.main([str(os.getpid()), "--duration", "0.1", "--page-delta", "100"])
        result = json.loads(output.getvalue())
        self.assertEqual(0, code, result)
        self.assertIn(result["status"], ("ok", "partial"))
        self.assertGreater(result["coverage"]["matched_thread_intervals"], 0)
        self.assertGreater(result["start_time_ticks"], 0)


if __name__ == "__main__":
    unittest.main()
