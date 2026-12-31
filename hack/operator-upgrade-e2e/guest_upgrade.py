# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""Activate a separately staged release on an existing guest."""

import os
from pathlib import Path
import sys

from compatibility import sha256
from release_pair import GW_IP, GW_NODE, VM_IP, require, run


def ssh(role):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "agent" / "e2e-kind"))
    import e2e as harness

    name, address = {"worker": ("operator-pair-vm", VM_IP), "gateway": (GW_NODE, GW_IP)}[role]
    key = Path(os.environ["RUNNER_TEMP"]) / name / "ssh" / "id_ed25519"
    return ["ssh", *harness.SSH_OPTS[:-1], str(key), f"{harness.VM_SSH_USER}@{address}"]


def upgrade_guest(role: str, binary: Path) -> None:
    remote = ssh(role)
    candidate = "./pair-agent-candidate"
    run("scp", *remote[1:-1], binary, f"{remote[-1]}:{candidate}", timeout=180)
    try:
        run(*remote, f"echo '{sha256(binary)}  {candidate}' | sha256sum -c - && chmod 700 {candidate}")
        run(*remote, f"sudo -n {candidate} agent-upgrade --preflight", timeout=120)
        run(*remote, f"sudo -n {candidate} agent-upgrade", timeout=600)
    finally:
        run(*remote, "rm -f " + candidate)


def active(remote, tag, digest):
    # Read the live executable, not a symlink which may already point at a new slot.
    output = run(*remote, "sudo -n bash -se", stdin="""
unit=unbounded-agent-daemon.service
systemctl is-active --quiet "$unit"
pid=$(systemctl show -p MainPID --value "$unit")
test "$pid" -gt 1
/proc/"$pid"/exe version
sha256sum /proc/"$pid"/exe
test "$pid" = "$(systemctl show -p MainPID --value "$unit")"
systemctl is-active --quiet "$unit"
""")
    lines = output.splitlines()
    # GoReleaser embeds .Version without the release tag's leading v.
    require(len(lines) == 2 and lines[0].split()[:2] == ["unbounded-agent", tag.removeprefix("v")]
            and lines[1].split()[:1] == [digest.removeprefix("sha256:")],
            "active agent version or digest mismatch")
    return {"version": tag, "digest": "sha256:" + lines[1].split()[0]}
