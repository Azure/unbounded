#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
"""Exact Miri allowlist for pure worker-runtime code; no io_uring, affinity, or filesystem syscalls."""

import argparse
import os
from pathlib import Path
import subprocess
import sys

TOOLCHAIN = "nightly-2025-11-21"
GROUPS = {
    "command": ("racer-io", [
        "xthread::command::tests::late_completion_after_producer_loss_is_rejected_and_dropped_once",
        "xthread::command::tests::cancellation_and_detachment_do_not_release_accepted_ownership",
        "xthread::command::tests::abandoning_pending_delivery_wakes_without_releasing_ownership",
        "xthread::command::tests::abandonment_during_waker_registration_returns_cancellation",
        "xthread::command::tests::abandoned_queued_completion_is_terminal_only_after_completion",
        "xthread::command::tests::abandoned_queued_stale_completion_waits_for_last_producer_loss",
        "xthread::command::tests::stale_and_duplicate_completions_cannot_replace_owned_result",
        "xthread::command::tests::completion_only_poll_fences_cancel_and_unread_drop_reclaims_budget",
        "xthread::command::tests::canceled_completion_poll_waits_for_reply_not_cancellation",
        "xthread::command::tests::admission_close_and_queue_drop_retain_receipt_capacity",
        "xthread::command::tests::admission_never_reopens_after_close_or_uninstall",
        "xthread::command::tests::abandoned_completion_destructor_can_reenter_reply",
        "xthread::command::tests::producer_clones_retain_loss_notification_until_last_owner",
    ]),
    "offload": ("racer-io", [
        "xthread::offload::tests::admission_raw_waker_and_scope_destructors_reenter_without_borrows",
        "xthread::offload::tests::registry_raw_waker_clone_drop_and_wake_allow_mutating_reentry",
        "xthread::offload::tests::client_completion_callbacks_can_receive_and_poll_reentrantly",
        "xthread::offload::tests::duplicate_registration_and_delivery_preserve_first_owner_and_stale_guard_is_inert",
        "xthread::offload::tests::result_destructors_can_reenter_delivery_registry",
        "xthread::offload::tests::success_and_failure_keep_credit_through_consumption",
        "xthread::offload::tests::accepted_registration_drop_fences_until_reap_and_completed_drop_reclaims",
        "xthread::offload::tests::worker_loss_fences_queued_but_not_executing_owners",
    ]),
    "scheduler": ("racer", [
        "drivers::tests::budget_backlog_wakes_outer_owner_and_nested_poll_cannot_replace_it",
        "drivers::tests::replacing_owner_drops_waker_outside_queue_borrows",
        "drivers::tests::blocked_driver_is_not_repolled_until_its_own_wake",
        "drivers::tests::owned_operation_progresses_after_request_receiver_disappears",
        "drivers::tests::recursive_poll_defers_children_and_crash_preserves_unused_permits",
    ]),
    "memory": ("racer-io", [
        "ring::owner::tests::inline_and_boxed_owners_round_trip_and_drop_once",
        "ring::owner::tests::overaligned_owners_are_boxed",
    ]),
    "rt-memory": ("racer-io", [
        "fs::files::memory_tests::shared_allocation_preserves_cursor_and_fails_oversized",
    ]),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("group", choices=[*GROUPS, "list"])
    args = parser.parse_args()
    if args.group == "list":
        for group, (package, tests) in GROUPS.items():
            print(f"{group} ({package}):\n  " + "\n  ".join(tests))
        return 0

    root = Path(__file__).resolve().parents[2]
    package, tests = GROUPS[args.group]
    command = [
        "timeout", "--signal=TERM", "--kill-after=10s", "1100s" if package == "racer" else "290s",
        "cargo", "+" + TOOLCHAIN, "miri", "test", "--locked",
        "--manifest-path", str(root / "cmd/racer/Cargo.toml"),
        "--target-dir", os.environ.get("RACER_IO_MIRI_TARGET_DIR", str(root / "tmp/racer-io-miri-target")),
        "-p", package, "--lib", "-j", "2",
        "--", "--exact", "--test-threads=1", *tests,
    ]
    # Keep Miri's default isolation, aliasing, alignment, and leak checks enabled.
    # Inherit only the tool/cache placement, not caller flags that weaken checks.
    environment = dict(os.environ, MIRIFLAGS="")
    if package == "racer":
        # The pinned Miri nightly predates if-let guard stabilization, which the
        # root crate uses. Enabling the gate does not change checked semantics.
        environment["RUSTFLAGS"] = "-Zcrate-attr=feature(if_let_guard)"
    print("Running: " + " ".join(command), flush=True)
    result = subprocess.run(command, env=environment, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True, check=False)
    print(result.stdout, end="", flush=True)
    if result.returncode:
        return result.returncode
    expected = f"test result: ok. {len(tests)} passed; 0 failed; 0 ignored;"
    if expected not in result.stdout:
        print("ERROR: exact allowlist did not execute every test: " + expected, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
