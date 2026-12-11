#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""Agent E2E Kind test.

Creates a QEMU VM, joins it to a Kind cluster using the production
provision install script, and validates workloads run on the new node.

The test follows a single linear sequence:
  1. Start node without a Machine CR (agent self-registers).
  2. Wait for the node to become Ready.
  3. Validate the Machine CR created by the agent.
   4. Update the Machine CR version and repave counter.
  5. Wait for the node to be upgraded.
  6. Reset the node.
  7. Rejoin the node and validate again.

Options:
    --verbose                          Enable diagnostic output (network diags).
    --node-config PATH                 JSON file with node config variant settings.
Subcommands (called as individual workflow steps):
    create-vm                          Create bridge networking and launch a QEMU VM.
    ensure-kind-bridge                 Verify/repair veth pair connecting Kind to VM bridge.
    configure-kind-node-ip             Advertise the Kind control-plane's VM-bridge IP.
    run-agent                          Build agent, generate bootstrap script, run on VM.
    prepare-blocked-network-vm         Install host packages before blocking VM egress.
    block-external-network             Block VM egress outside the local e2e networks.
    unblock-external-network           Remove VM external egress block rules.
    wait-for-node                      Wait for the node to appear and become Ready.
    validate-host-nspawn-distro        Verify the nspawn machine distro matches the host.
    validate-node-config               Verify configured node and kubelet settings.
    validate-device-refresh-after-host-reboot
                                       Verify discovered devices refresh on host boot.
    dump-persisted-agent-config        Print persisted agent config files from the VM.
    validate-workload                  Deploy test pods on the agent node.
    validate-kube-proxy                Verify kube-proxy is Running on all nodes.
    install-machine-crd                Install Machine CRD and bootstrapper RBAC.
    deploy-unbounded-net-controller    Deploy unbounded-net controller into Kind.
    start-machina-controller           Deploy the machina controller into Kind.
    validate-machina-controller        Verify machina creates an MCV.
    validate-controllers-healthy       Verify controllers are not crashing or repeating errors.
    delete-machine-cr                  Delete the Machine CR.
    validate-machine-cr-created        Verify agent self-registered a Machine CR.
    validate-node-reboot-operation     Verify NodeReboot MachineOperation restarts the node.
    validate-host-agent-upgrade        Verify host-driven upgrade adopts a single-binary deployment.
    validate-agent-upgrade-operation   Verify AgentUpgrade switches the host daemon binary.
    validate-agent-upgrade-rollback    Verify AgentUpgrade rollback restores last-known-good.
    validate-isolation-mode            Verify the host recorded and runs the ISOLATION_MODE node stack.
    validate-isolation-exec-logs       Verify unbounded-agent exec and logs reach the node stack.
    validate-isolation-soft-reboot     Verify NodeReboot restarts only the node stack.
    change-to-<mode>                   Declare spec.isolation, delete the Node, and verify the repave applied it.
    validate-isolation-status          Verify status.isolation and the IsolationDrift condition.
    reconcile-machine-isolation-spec   Set spec.isolation to the applied mode and verify drift clears.
    declare-isolation-mismatch         Set spec.isolation to an unapplied mode and verify drift appears.
    validate-reprovision-refused       Declare a mode that needs a reprovision without the opt-in and
                                       verify the change is refused and the node stays in its mode.
    validate-experimental-refused      Declare container on a host whose agent config does not opt in and
                                       verify the change is refused and the node stays in its mode.
    validate-change-needs-nspawn-runtime
                                       Verify a change to nspawn is refused while the host lacks machinectl.
    install-nspawn-runtime             Install systemd-container on the host.
    validate-change-rollback-config    Fail an in-place change and verify shared host config is restored.
    validate-change-rollback-to-container
                                       Fail an in-place change to container and verify rollback.
    validate-isolation-preflight      Run preflight with --isolation and verify the mode's own check ran.
    reset-agent-on-host                Run unbounded-agent reset on the host and verify it is clean.
    validate-no-reprovision-handoff    Verify no reprovision handoff unit or staged config is left.
    validate-same-mode-declaration     Declare the applied mode and verify nothing moves or is recorded.
    collect-isolation-evidence         Print the mode state of the VM and Machine as one JSON line.
    validate-node-repave-upgrade       Verify OnDelete repave applies a new MCV Kubernetes version.
                                       Also verifies private bpffs isolation across repave.
    validate-node-configs              Discover and validate node config scenarios in parallel.
    collect-logs                       Collect VM and cluster diagnostic logs.
    reset-agent                        Trigger AgentReset and verify cleanup.
    cleanup                            Tear down VM, networking, and Kind cluster.
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import datetime
import functools
import hashlib
import http.client
import ipaddress
import json
import os
import re
import secrets
import shutil
import shlex
import subprocess
import sys
import textwrap
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field, replace
from http.server import HTTPServer, SimpleHTTPRequestHandler
from pathlib import Path
from threading import Thread
from typing import Any, Callable
from xml.etree import ElementTree

import isolation_report
import kind_kubeconfig
import ukiboot

# ---------------------------------------------------------------------------
# Paths and defaults
# ---------------------------------------------------------------------------
REPO_ROOT = Path(__file__).resolve().parent.parent.parent.parent

VM_NAME = os.environ.get("VM_NAME", "agent-e2e")
VM_MEMORY = os.environ.get("VM_MEMORY", "4096")
VM_CPUS = os.environ.get("VM_CPUS", "2")
VM_DISK_SIZE = os.environ.get("VM_DISK_SIZE", "20G")
VM_SUBNET = os.environ.get("VM_SUBNET", "192.168.100")
VM_IP = os.environ.get("VM_IP", f"{VM_SUBNET}.10")
VM_GATEWAY = f"{VM_SUBNET}.1"
VM_DIR = Path(os.environ.get("VM_DIR", str(REPO_ROOT / ".vm-e2e")))
# Uploaded by the CI logs action.
LOGS_DIR = REPO_ROOT / "logs"
HOST_BASE_OS = os.environ.get("HOST_BASE_OS", "ubuntu2404")
HOST_IMAGE_URL = os.environ.get("HOST_IMAGE_URL", "")
VM_SSH_USER = os.environ.get("VM_SSH_USER", "ubuntu")
NODE_CONFIG_DIR = REPO_ROOT / "hack" / "agent" / "e2e-kind" / "node-configs"

KIND_CLUSTER_NAME = os.environ.get("KIND_CLUSTER_NAME", "kind")
KIND_CONTAINER = f"{KIND_CLUSTER_NAME}-control-plane"
AGENT_MACHINE_NAME = os.environ.get("AGENT_MACHINE_NAME", "agent-e2e")
AGENT_DEBUG = os.environ.get("AGENT_DEBUG", "")
OFFLINE_BOOTSTRAP = os.environ.get("OFFLINE_BOOTSTRAP", "").lower() in ("1", "true", "yes")
# Beside the host root, where the agent docs suggest hosts stage files.
OFFLINE_ARTIFACTS_DIR = "/opt/unbounded/artifacts"

# A release before the host root. The migration suite installs it, and returns
# to it after moving to this build. The default is the latest published one,
# which is what hosts being moved most likely run. Its layout under /usr/local
# is the one v0.8.0, the earlier default, has.
LEGACY_AGENT_VERSION = os.environ.get("LEGACY_AGENT_VERSION", "v0.12.0")
LEGACY_AGENT_RELEASE_URL = f"https://github.com/Azure/unbounded/releases/download/{LEGACY_AGENT_VERSION}"
LEGACY_AGENT_TARBALL = "unbounded-agent-linux-amd64.tar.gz"

# Site name used when generating the bootstrap script via kubectl-unbounded.
E2E_SITE_NAME = os.environ.get("E2E_SITE_NAME", "e2e")

# Fixed nspawn machine names used by unbounded-agent (decoupled from the kube node name).
NSPAWN_MACHINE_NAMES = ["kube1", "kube2"]

# Isolation mode under test, from ISOLATION_MODE: nspawn, none or container.
# Empty is today's behavior: no --isolation flag is passed, the host runs the
# default nspawn mode, and every existing step behaves exactly as before. A new
# mode is added here, with its node-stack checks in the helpers that branch on
# isolation_mode(), its preflight check in PREFLIGHT_MODE_CHECKS and any pair it
# changes in place in IN_PLACE_PAIRS.
ISOLATION_MODES = ("nspawn", "none", "container")
ISOLATION_MODE = os.environ.get("ISOLATION_MODE", "")
if ISOLATION_MODE and ISOLATION_MODE not in ISOLATION_MODES:
    sys.exit(f"ISOLATION_MODE must be one of {', '.join(ISOLATION_MODES)}, got {ISOLATION_MODE!r}")
# container is experimental: the agent refuses it unless its configuration sets
# Experimental.ContainerIsolation, which manual-bootstrap writes for
# --experimental-container-isolation. The bootstrap passes the flag whenever
# ISOLATION_MODE is set, so an nspawn host can change to container later, and
# for the suites in CONTAINER_OPT_IN_SUITES. E2E_EXPERIMENTAL_CONTAINER_ISOLATION=1
# forces it for a default run.
EXPERIMENTAL_CONTAINER_ISOLATION = os.environ.get("E2E_EXPERIMENTAL_CONTAINER_ISOLATION", "") == "1"
# Node-stack root and supervising unit of the container mode
# (container.DefaultBase and container.UnitName in pkg/agent/isolation/container).
# The slot directory is the container's rootfs; the OCI bundles live beside the
# slots, each slot has a private bpffs, and runc is installed by the agent.
CONTAINER_ROOT_BASE = "/var/lib/unbounded/containers"
CONTAINER_BUNDLE_BASE = f"{CONTAINER_ROOT_BASE}/bundles"
CONTAINER_UNIT_GLOB = "unbounded-node-*.service"
CONTAINER_BPFFS_BASE = "/run/bpffs"
CONTAINER_RUNC = "/opt/unbounded/runtime/runc"
# The journal an in-place mode change keeps while it runs.
IN_PLACE_JOURNAL = "/etc/unbounded/agent/isolation-migration.json"
# Agent-owned units and install base of the none mode (pkg/agent/isolation/none).
NONE_NODE_BASE = "/opt/unbounded/node"
NONE_UNITS = ("unbounded-containerd.service", "unbounded-kubelet.service")
# The reprovision handoff a mode change stages to survive its own reset: the
# directory holds a copy of the agent and the target configuration, which
# carries the bootstrap token, and the unit runs the handoff.
REPROVISION_DIR = "/var/lib/unbounded-agent-reprovision"
REPROVISION_UNIT = "unbounded-agent-reprovision.service"
# The Machine annotation that allows a mode change by reprovision
# (unboundedv1alpha3.AnnotationAllowReprovision).
ALLOW_REPROVISION_ANNOTATION = "unbounded-cloud.io/allow-reprovision"

BRIDGE_NAME = "virbr-e2e"
TAP_NAME = os.environ.get("TAP_NAME", "tap-e2e")
SERVE_PORT = 8199
AGENT_UPGRADE_ROLLBACK_MESSAGE_FRAGMENT = "rolled back"

# Set to True by --verbose flag; gates diagnostic output.
VERBOSE = False

SSH_KEY_DIR = VM_DIR / "ssh"
SSH_KEY = SSH_KEY_DIR / "id_ed25519"
SSH_OPTS = [
    "-o", "StrictHostKeyChecking=no",
    "-o", "UserKnownHostsFile=/dev/null",
    "-o", "ConnectTimeout=10",
    "-i", str(SSH_KEY),
]
SSH_TARGET = f"{VM_SSH_USER}@{VM_IP}"

KUBECTL = "kubectl"
KUBECTL_UNBOUNDED = str(REPO_ROOT / "bin" / "kubectl-unbounded")
CONTAINER_ENGINE = os.environ.get("CONTAINER_ENGINE", "docker")
MACHINA_E2E_IMAGE = os.environ.get("MACHINA_E2E_IMAGE", "machina:agent-e2e")
NET_CONTROLLER_E2E_IMAGE = os.environ.get(
    "NET_CONTROLLER_E2E_IMAGE",
    "unbounded-net-controller:agent-e2e",
)
AGENT_ARTIFACTS_BUILDER = str(REPO_ROOT / "bin" / "agent-artifacts-builder")
ORAS = str(REPO_ROOT / "bin" / "oras")
LOCAL_ARTIFACT_REGISTRY_NAME = f"{KIND_CLUSTER_NAME}-bootstrap-artifacts-registry"
LOCAL_ARTIFACT_REGISTRY_PORT = os.environ.get("LOCAL_ARTIFACT_REGISTRY_PORT", "5000")
ORAS_LOGGED_IN_REGISTRIES: set[str] = set()

TEST_NS = "e2e-workload-test"
# Unified install namespace for unbounded components (machina, net, ...).
# Matches the Makefile UNBOUNDED_NAMESPACE default that the rendered
# manifests deploy into.
UNBOUNDED_NS = "unbounded-system"
E2E_WORKLOAD_IMAGE = "docker.io/library/busybox:1.36"
MACHINE_CONFIG_NAME = f"{AGENT_MACHINE_NAME}-config"
# The agent's host root, and where agents released before it installed their
# files. A host installed by an older agent keeps its files under the legacy
# root, and the current agent links the host root to it. The root's parent is
# not the agent's: hosts stage files there, such as offline artifacts.
HOST_ROOT_PARENT = "/opt/unbounded"
HOST_ROOT = f"{HOST_ROOT_PARENT}/agent"
LEGACY_HOST_ROOT = "/usr/local"
DAEMON_BIN_DIR = f"{HOST_ROOT}/bin"
DAEMON_BINARY = f"{DAEMON_BIN_DIR}/unbounded-agent"
DAEMON_BINARY_BLUE = f"{DAEMON_BIN_DIR}/unbounded-agent-blue"
DAEMON_BINARY_GREEN = f"{DAEMON_BIN_DIR}/unbounded-agent-green"
DAEMON_BINARY_CURRENT = f"{DAEMON_BIN_DIR}/unbounded-agent-current"
DAEMON_BINARY_LAST_GOOD = f"{DAEMON_BIN_DIR}/unbounded-agent-last-good"
BPFFS_SENTINEL = "unbounded-e2e-bpffs-sentinel"
DEVICE_REFRESH_PATH = "/dev/infiniband/unbounded-e2e-zero"
DEVICE_REFRESH_TMPFILES_PATH = "/etc/tmpfiles.d/unbounded-e2e-device.conf"


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
def log(msg: str) -> None:
    print(f"[INFO]  {msg}", flush=True)


def warn(msg: str) -> None:
    """Report a problem that does not fail the run. msg may hold remote
    output. In GitHub Actions every line of the log is read for workflow
    commands, so it is printed once, escaped, as a warning, and never as raw
    lines, where a line break in it could start a command of its own."""
    if os.environ.get("GITHUB_ACTIONS") == "true":
        escaped = msg.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
        print(f"::warning::{escaped}", flush=True)
    else:
        print(f"[WARN]  {msg}", flush=True)


def die(msg: str) -> None:
    print(f"[ERROR] {msg}", file=sys.stderr, flush=True)
    sys.exit(1)


def diag(msg: str) -> None:
    """Print a diagnostic message only when --verbose is active."""
    if VERBOSE:
        print(f"[DIAG]  {msg}", flush=True)


def _nm_unmanage(iface: str) -> None:
    """Tell NetworkManager to leave *iface* alone.

    NetworkManager can silently detach interfaces from their bridge master.
    Calling ``nmcli device set <iface> managed no`` prevents this.  The
    setting is runtime-only (resets when NM restarts) so it does not touch
    any persistent configuration files.

    No-op if ``nmcli`` is not installed or if the command fails (NM may not
    be running).
    """
    if shutil.which("nmcli") is None:
        return
    result = subprocess.run(
        ["sudo", "nmcli", "device", "set", iface, "managed", "no"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False,
    )
    if result.returncode == 0:
        diag(f"Told NetworkManager to ignore {iface}")
    else:
        diag(f"nmcli device set {iface} managed no failed (rc={result.returncode}), continuing")


def run(args: list[str], **kw: Any) -> subprocess.CompletedProcess[str]:
    return subprocess.run(args, check=True, **kw)


def run_quiet(args: list[str], **kw: Any) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, **kw,
    )


def download_file(url: str, destination: Path, auth: str = "") -> None:
    config = curl_auth_config(auth)
    try:
        run([
            "curl",
            "-fsSL",
            "--connect-timeout", "30",
            "--retry", "5",
            "--retry-delay", "5",
            "--retry-all-errors",
            "--remove-on-error",
            *(["--config", "-"] if config else []),
            "-o", str(destination),
            url,
        ], input=config, text=True)
    except subprocess.CalledProcessError as exc:
        die(f"downloading {url} failed (curl exit {exc.returncode})")


def http_get(url: str, auth: str = "") -> str:
    config = curl_auth_config(auth)
    try:
        return capture([
            "curl", "-fsSL", "--connect-timeout", "30",
            "--retry", "3", "--retry-delay", "2", "--retry-all-errors",
            *(["--config", "-"] if config else []), url,
        ], input=config)
    except subprocess.CalledProcessError as exc:
        die(f"fetching {url} failed (curl exit {exc.returncode})")
        raise AssertionError("unreachable") from exc


def curl_auth_config(auth: str) -> str:
    """Return a curl config with a bearer token for Azure Blob Storage, whose
    account disables shared keys and SAS. It goes to curl on stdin, because a
    failed command prints its arguments, and is masked in GitHub's log."""
    if not auth:
        return ""

    if auth != "azure-storage":
        die(f"unknown auth mode {auth!r}")

    token = capture([
        "az", "account", "get-access-token",
        "--resource", "https://storage.azure.com/",
        "--query", "accessToken", "-o", "tsv",
    ])
    if os.environ.get("GITHUB_ACTIONS") == "true":
        print(f"::add-mask::{token}", flush=True)

    return f'header = "Authorization: Bearer {token}"\nheader = "x-ms-version: 2021-12-02"\n'


def verify_sha256(path: Path, expected: str) -> None:
    """Fail, and remove the file, unless a download matches its published digest."""
    got = file_sha256(path)
    if got != expected.lower():
        path.unlink(missing_ok=True)
        die(f"{path.name} sha256 {got} does not match the published {expected}")


def file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)

    return digest.hexdigest()


def capture(args: list[str], **kw: Any) -> str:
    result = subprocess.run(args, capture_output=True, text=True, **kw)
    if result.returncode != 0:
        raise subprocess.CalledProcessError(result.returncode, args, result.stdout, result.stderr)
    return result.stdout.strip()


def ssh_cmd(*remote_args: str) -> subprocess.CompletedProcess[str]:
    return run(["ssh", *SSH_OPTS, SSH_TARGET, *remote_args])


def ssh_capture(command: str) -> str:
    return capture(["ssh", *SSH_OPTS, SSH_TARGET, command])


def ssh_capture_quiet(command: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["ssh", *SSH_OPTS, SSH_TARGET, command],
        capture_output=True,
        text=True,
        check=False,
    )


def bounded_ssh(command: str, deadline: float, *, check: bool = False) -> subprocess.CompletedProcess[str]:
    """Bound connection and remote execution by the remaining wall-clock budget."""
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError(f"SSH deadline exhausted: {command}")
    try:
        result = subprocess.run(["ssh", *SSH_OPTS, SSH_TARGET, command],
                                capture_output=True, text=True, timeout=min(15, remaining))
    except subprocess.TimeoutExpired as exc:
        if check:
            raise TimeoutError(f"SSH command timed out: {command}") from exc
        return subprocess.CompletedProcess(["ssh"], 255, "", "SSH command timed out")
    if check:
        result.check_returncode()
    return result


def recovered_hostname_warning(status: dict[str, Any]) -> bool:
    warnings = status.get("recoverable_errors", {})
    expected = f"Failed to set the hostname to {VM_NAME} ({VM_NAME})"
    return (HOST_BASE_OS == "fedora" and isinstance(warnings, dict)
            and set(warnings) == {"WARNING"} and bool(warnings["WARNING"])
            and all(message == expected for message in warnings["WARNING"]))


def wait_for_cloud_init() -> None:
    """Require preparation completion; verify the narrowly known recovered warning."""
    deadline = time.monotonic() + 600
    while time.monotonic() < deadline:
        result = bounded_ssh("sudo cloud-init status --format json", deadline)
        if result.returncode == 255:
            time.sleep(2)
            continue
        try:
            status = json.loads(result.stdout)
        except json.JSONDecodeError:
            status = {}
        if status.get("errors") or status.get("status") in ("error", "disabled"):
            break
        if status.get("status") == "done" and result.returncode in (0, 2):
            if result.returncode == 2:
                if not recovered_hostname_warning(status):
                    break
                hostname = bounded_ssh("hostname", deadline)
                static = bounded_ssh("hostnamectl --static", deadline)
                if (hostname.returncode != 0 or static.returncode != 0
                        or hostname.stdout.strip() != VM_NAME or static.stdout.strip() != VM_NAME):
                    break
            marker = bounded_ssh("sudo test -s /etc/agent/provisioned", deadline)
            if marker.returncode == 0:
                if result.returncode == 2:
                    log("Cloud-init completed with recovered hostname warning; hostnames and preparation marker verified")
                return
            break
        if result.returncode not in (0, 2):
            break
        time.sleep(2)
    diagnostic = bounded_ssh("sudo cloud-init status --long; sudo journalctl -u cloud-final.service --no-pager -n 60; sudo tail -n 100 /var/log/cloud-init.log",
                             time.monotonic() + 15)
    die("cloud-init preparation failed or timed out:\n" + diagnostic.stdout + diagnostic.stderr)


def scp_cmd(src: str, dst: str) -> subprocess.CompletedProcess[str]:
    return run(["scp", *SSH_OPTS, src, dst])


def scp_from_vm(src: str, dst: Path) -> subprocess.CompletedProcess[str]:
    return run(["scp", *SSH_OPTS, f"{SSH_TARGET}:{src}", str(dst)])


def kubectl(args: list[str], **kw: Any) -> subprocess.CompletedProcess[str]:
    return run([KUBECTL, *args], **kw)


def kubectl_capture(args: list[str]) -> str:
    return capture([KUBECTL, *args])


def kind_api_server_url() -> str:
    """Return the Kind API server URL reachable from the VM bridge."""

    kind_ip = capture([
        "docker", "inspect", KIND_CONTAINER,
        "--format", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
    ])
    if not kind_ip:
        die("Could not determine Kind control-plane container IP")

    return f"https://{kind_ip}:6443"


def image_context_name(image: str) -> str:
    """Return a filesystem-safe name for an e2e image build context."""

    return re.sub(r"[^A-Za-z0-9_.-]+", "-", image).strip("-") or "image"


def build_e2e_controller_image(image: str, binary_path: Path, entrypoint: str) -> None:
    """Build a small local controller image from an already-built binary."""

    if shutil.which(CONTAINER_ENGINE) is None:
        die(f"{CONTAINER_ENGINE} is required but not found in PATH")

    if not binary_path.exists():
        die(f"Controller binary not found: {binary_path}")

    context_dir = VM_DIR / "images" / image_context_name(image)
    context_dir.mkdir(parents=True, exist_ok=True)
    image_binary = context_dir / entrypoint
    dockerfile = context_dir / "Containerfile"
    shutil.copy2(binary_path, image_binary)
    dockerfile.write_text(textwrap.dedent(f"""\
        FROM ubuntu:24.04
        COPY {entrypoint} /usr/local/bin/{entrypoint}
        ENTRYPOINT ["/usr/local/bin/{entrypoint}"]
    """))

    log(f"Building local e2e image {image}...")
    run([CONTAINER_ENGINE, "build", "-t", image, "-f", str(dockerfile), str(context_dir)])


def load_image_into_kind(image: str) -> None:
    """Load a locally-built image into the Kind cluster."""

    if shutil.which("kind") is None:
        die("kind is required but not found in PATH")

    log(f"Loading image {image} into Kind cluster '{KIND_CLUSTER_NAME}'...")
    if CONTAINER_ENGINE == "docker":
        run(["kind", "load", "docker-image", image, "--name", KIND_CLUSTER_NAME])
        return

    archive = VM_DIR / f"{image_context_name(image)}.tar"
    run([CONTAINER_ENGINE, "save", "-o", str(archive), image])
    run(["kind", "load", "image-archive", str(archive), "--name", KIND_CLUSTER_NAME])


def apply_manifest(path: Path) -> None:
    """Apply a manifest file, failing with a clear message when missing."""

    if not path.exists():
        die(f"Manifest not found: {path}")

    kubectl(["apply", "-f", str(path)])


def set_manifest_image_pull_policy(path: Path, policy: str) -> None:
    """Set the single imagePullPolicy in a rendered manifest."""

    if not path.exists():
        die(f"Manifest not found: {path}")

    old = "imagePullPolicy: Always"
    new = f"imagePullPolicy: {policy}"
    contents = path.read_text()
    if contents.count(old) != 1:
        die(f"Expected exactly one '{old}' entry in {path}")

    path.write_text(contents.replace(old, new, 1))


def wait_for_rollout(namespace: str, resource: str, timeout: str = "180s") -> None:
    """Wait for a Kubernetes workload rollout."""

    kubectl(["-n", namespace, "rollout", "status", resource, f"--timeout={timeout}"])


def print_controller_logs(namespace: str, label: str) -> None:
    """Print current and previous logs for matching controller pods."""

    subprocess.run(
        [KUBECTL, "logs", "-n", namespace, "--all-containers", "--prefix", "-l", label],
        check=False,
    )
    subprocess.run(
        [
            KUBECTL, "logs", "-n", namespace, "--all-containers", "--prefix",
            "--previous", "-l", label,
        ],
        check=False,
    )


def _normalize_controller_error_line(line: str) -> str:
    """Normalize volatile fields in controller log lines before comparing."""

    line = line.strip()
    if not line:
        return ""

    parts = line.split(maxsplit=1)
    if len(parts) == 2 and "/" in parts[0]:
        line = parts[1]

    line = re.sub(r"\b\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z?\b", "<ts>", line)
    line = re.sub(r"\b[0-9a-f]{8,}\b", "<hex>", line)
    return re.sub(r"\s+", " ", line)


def _controller_logs(namespace: str, label: str, previous: bool = False) -> str:
    args = [
        KUBECTL, "logs", "-n", namespace, "--all-containers", "--prefix",
        "-l", label,
    ]
    if previous:
        args.insert(-2, "--previous")

    result = subprocess.run(args, capture_output=True, text=True, check=False)
    if result.returncode != 0 and not previous:
        raise subprocess.CalledProcessError(result.returncode, args, result.stdout, result.stderr)

    return result.stdout


def _validate_controller_health(name: str, namespace: str, label: str) -> None:
    log(f"Checking {name} controller pod health...")
    pod_list = json.loads(kubectl_capture([
        "get", "pods", "-n", namespace, "-l", label, "-o", "json",
    ]))
    pods = pod_list.get("items", [])
    if not pods:
        die(f"{name} controller has no pods matching {label}")

    unhealthy: list[str] = []
    for pod in pods:
        pod_name = pod["metadata"]["name"]
        phase = pod.get("status", {}).get("phase", "")
        if phase != "Running":
            unhealthy.append(f"{pod_name}: phase={phase}")

        for status in pod.get("status", {}).get("containerStatuses", []):
            container = status.get("name", "<unknown>")
            restart_count = int(status.get("restartCount", 0))
            if restart_count != 0:
                unhealthy.append(f"{pod_name}/{container}: restartCount={restart_count}")

            state = status.get("state", {})
            waiting = state.get("waiting")
            if waiting:
                reason = waiting.get("reason", "")
                if reason in {"CrashLoopBackOff", "Error"}:
                    unhealthy.append(f"{pod_name}/{container}: waiting={reason}")

            terminated = state.get("terminated")
            if terminated and int(terminated.get("exitCode", 0)) != 0:
                unhealthy.append(
                    f"{pod_name}/{container}: terminated={terminated.get('reason', '')}"
                )

    if unhealthy:
        print_controller_logs(namespace, label)
        die(f"{name} controller unhealthy: {'; '.join(unhealthy)}")

    log(f"Checking {name} controller logs for repeated errors...")
    repeated_errors: dict[str, int] = {}
    for line in _controller_logs(namespace, label).splitlines():
        if not re.search(r"\b(error|fatal|panic)\b|level=error|\"level\":\"error\"", line, re.I):
            continue

        normalized = _normalize_controller_error_line(line)
        if not normalized:
            continue

        repeated_errors[normalized] = repeated_errors.get(normalized, 0) + 1

    repeated_errors = {
        line: count for line, count in repeated_errors.items()
        if count >= 3
    }
    if repeated_errors:
        print_controller_logs(namespace, label)
        details = "; ".join(
            f"{count}x {line}" for line, count in sorted(repeated_errors.items())
        )
        die(f"{name} controller has repeating error logs: {details}")

    previous_logs = _controller_logs(namespace, label, previous=True).strip()
    if previous_logs:
        print(previous_logs, flush=True)
        die(f"{name} controller has previous container logs")

    log(f"{name} controller is healthy")


def active_nspawn_machine() -> str:
    for machine in NSPAWN_MACHINE_NAMES:
        result = ssh_capture_quiet(f"sudo machinectl show {machine}")
        if result.returncode == 0:
            return machine
    die("no active nspawn machine found")


def machine_shell_command(machine: str, command: str) -> str:
    """Return the host command that runs *command* in nspawn machine *machine*.

    It uses systemd-run --pipe --wait, which passes the command's output and
    exit status back. machinectl shell does not: without a terminal it shows
    nothing and exits 0 whatever the command does, so checks run through it
    could never fail."""
    return (f"sudo systemd-run -M {machine} --wait --pipe --quiet "
            f"/bin/sh -lc {shlex.quote(command)}")


def machine_shell(machine: str, command: str) -> str:
    return ssh_capture(machine_shell_command(machine, command))


def machine_shell_quiet(machine: str, command: str) -> subprocess.CompletedProcess[str]:
    return ssh_capture_quiet(machine_shell_command(machine, command))


def nspawn_os_release(machine: str) -> str:
    result = ssh_capture_quiet(f"sudo cat /var/lib/machines/{machine}/etc/os-release")
    if result.returncode == 0 and result.stdout.strip():
        return result.stdout

    diag(f"Could not read /var/lib/machines/{machine}/etc/os-release directly; running cat in the machine")
    return machine_shell(machine, "cat /etc/os-release")


def parse_os_release(content: str) -> dict[str, str]:
    values: dict[str, str] = {}
    for raw_line in content.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        values[key.strip()] = value.strip().strip("\"'")
    return values


def normalize_os_release_id(value: str) -> str:
    return "".join(ch for ch in value.lower() if ch.isalnum())


def is_rpm_based_os_release_id(value: str) -> bool:
    return normalize_os_release_id(value) in {
        "almalinux",
        "amzn",
        "azurelinux",
        "centos",
        "fedora",
        "ol",
        "rhel",
        "rocky",
        "sles",
        "suse",
    }


def is_rpm_based_os_release(values: dict[str, str]) -> bool:
    if is_rpm_based_os_release_id(values.get("ID", "")):
        return True
    return any(is_rpm_based_os_release_id(token) for token in values.get("ID_LIKE", "").split())


def distro_from_os_release(values: dict[str, str]) -> str:
    distro_id = normalize_os_release_id(values.get("ID", ""))
    version_id = values.get("VERSION_ID", "")
    if distro_id == "ubuntu":
        if version_id.startswith("24.04"):
            return "ubuntu2404"
        if version_id.startswith("26.04"):
            return "ubuntu2604"
    if distro_id in {"azurelinux", "azlinux"} and version_id.startswith("3"):
        return "azlinux3"
    if is_rpm_based_os_release(values):
        return "rpm"
    return ""


def expected_nspawn_distro_for_host(host_distro: str) -> str:
    if host_distro in {"ubuntu2404", "ubuntu2604"}:
        return host_distro
    if host_distro in {"azlinux3", "rpm"}:
        return "azlinux3"
    return "ubuntu2404"


def validate_host_nspawn_distro() -> None:
    host_release = parse_os_release(ssh_capture("cat /etc/os-release"))
    host_distro = distro_from_os_release(host_release)
    if not host_distro:
        die(f"unsupported host distro from /etc/os-release: ID={host_release.get('ID', '')!r} "
            f"VERSION_ID={host_release.get('VERSION_ID', '')!r}")

    machine = active_nspawn_machine()
    nspawn_release = parse_os_release(nspawn_os_release(machine))
    nspawn_distro = distro_from_os_release(nspawn_release)
    expected = expected_nspawn_distro_for_host(host_distro)
    if nspawn_distro != expected:
        die(f"host/nspawn distro mismatch: host={host_distro}, "
            f"nspawn={nspawn_distro or '<unknown>'}, expected nspawn={expected}")

    log(f"Host/nspawn distro pair is valid: host={host_distro}, "
        f"nspawn={nspawn_distro}, machine={machine}")


def isolation_mode() -> str:
    """Return the isolation mode under test. Empty ISOLATION_MODE is nspawn."""
    return ISOLATION_MODE or "nspawn"


def parse_applied_isolation(applied_config: str) -> str:
    """Return the isolation mode recorded in an applied-config JSON document.
    A missing or empty value is nspawn, as for a host written by an older agent."""
    value = json.loads(applied_config).get("Isolation", "")
    return value or "nspawn"


def applied_config_files() -> list[str]:
    """Return the applied-config files on the VM, one per node-stack slot."""
    # Regular files only: a test fault can leave a directory with such a name.
    out = ssh_capture_quiet(
        "sudo sh -c 'for f in /etc/unbounded/agent/*-applied-config.json; do [ -f \"$f\" ] && echo \"$f\"; done 2>/dev/null'")
    return out.stdout.split()


def applied_isolation() -> str:
    """Return the isolation mode the host recorded, failing if none is applied
    or the applied configs disagree."""
    files = applied_config_files()
    if not files:
        die("no applied config found on the host")
    modes = {parse_applied_isolation(ssh_capture(f"sudo cat {path}")) for path in files}
    if len(modes) != 1:
        die(f"applied configs record different isolation modes: {sorted(modes)}")
    return modes.pop()


def node_exec(command: str) -> str:
    """Run a shell command in the node stack. nspawn keeps its existing
    machinectl path; other modes use the agent's exec subcommand."""
    if isolation_mode() == "nspawn":
        return machine_shell(active_nspawn_machine(), command)
    return ssh_capture(f"sudo {DAEMON_BINARY} exec -- /bin/sh -c {shlex.quote(command)}")


def container_slots_from_units(units_output: str) -> list[str]:
    """Return the slots whose unbounded-node-<slot>.service appears in
    `systemctl list-units --no-legend` output."""
    slots = []
    for line in units_output.splitlines():
        fields = line.split()
        # A failed unit is listed with a leading status marker.
        if fields and fields[0] in ("*", "\u25cf"):
            fields = fields[1:]
        if fields and fields[0].startswith("unbounded-node-") and fields[0].endswith(".service"):
            slots.append(fields[0][len("unbounded-node-"):-len(".service")])
    return slots


def active_container_slot() -> str:
    """Return the slot of the one active unbounded-node-<slot>.service, failing
    unless exactly one runs."""
    units = ssh_capture_quiet(f"sudo systemctl list-units --no-legend --state=active '{CONTAINER_UNIT_GLOB}'")
    slots = container_slots_from_units(units.stdout)
    if len(slots) != 1:
        die(f"container mode must run exactly one {CONTAINER_UNIT_GLOB} unit, found {slots}")
    return slots[0]


def none_current_version() -> str:
    """Return the version the none mode's current link selects, or empty."""
    out = ssh_capture_quiet(f"sudo readlink {NONE_NODE_BASE}/current")
    return os.path.basename(out.stdout.strip())


def isolation_node_marker() -> str:
    """Return a value that changes when a repave or upgrade replaces the node
    stack: the current version for none, the slot name otherwise."""
    if isolation_mode() == "none":
        return none_current_version()
    files = applied_config_files()
    return ",".join(sorted(os.path.basename(f).removesuffix("-applied-config.json") for f in files))


def validate_isolation_mode() -> None:
    """Assert the host recorded the requested mode and runs its node stack the
    way that mode defines."""
    mode = isolation_mode()
    recorded = applied_isolation()
    if recorded != mode:
        die(f"applied config records isolation {recorded!r}, expected {mode!r}")
    if mode == "nspawn":
        log(f"Applied isolation {recorded}, active machine {active_nspawn_machine()}")
        return
    machines = ssh_capture_quiet("sudo sh -c 'machinectl list --no-legend 2>/dev/null | wc -l'")
    if machines.stdout.strip() not in ("", "0"):
        die(f"{mode} mode must not run an nspawn machine, machinectl lists: {machines.stdout.strip()}")
    if mode == "none":
        for unit in NONE_UNITS:
            ssh_cmd(f"sudo systemctl is-active {unit}")
        if not none_current_version():
            die(f"{NONE_NODE_BASE}/current is not a link to an installed version")
    elif mode == "container":
        slot = active_container_slot()
        # The slot directory is the container's rootfs (container.Root), so it
        # holds the unpacked image directly, next to its OCI bundle, and the
        # slot has a private bpffs mount.
        ssh_cmd(f"sudo test -f {CONTAINER_ROOT_BASE}/{slot}/etc/os-release")
        ssh_cmd(f"sudo test -f {CONTAINER_BUNDLE_BASE}/{slot}/config.json")
        ssh_cmd(f"sudo test -x {CONTAINER_RUNC}")
        ssh_cmd(f"sudo mountpoint -q {CONTAINER_BPFFS_BASE}/{slot}")
        ssh_cmd(f"sudo {DAEMON_BINARY} exec -- /bin/true")
    log(f"Isolation mode {mode} verified on the host")


def validate_isolation_exec_logs() -> None:
    """Assert the backend-neutral exec and logs subcommands work in every mode."""
    marker = f"e2e-exec-{int(time.time())}"
    out = ssh_capture(f"sudo {DAEMON_BINARY} exec -- /bin/echo {marker}")
    if marker not in out:
        die(f"unbounded-agent exec did not run in the node stack: {out!r}")
    logs = ssh_capture(f"sudo {DAEMON_BINARY} logs --unit kubelet --lines 20")
    if not logs.strip():
        die("unbounded-agent logs --unit kubelet returned no output")
    log("unbounded-agent exec and logs work")


def node_stack_start_marker() -> str:
    """Return a value that changes when the kubelet of the node stack is
    restarted: its ActiveEnterTimestampMonotonic, read through
    `unbounded-agent exec` so the same command works in every mode. Empty when
    it cannot be read."""
    unit = "unbounded-kubelet.service" if isolation_mode() == "none" else "kubelet.service"
    result = ssh_capture_quiet(
        f"sudo {DAEMON_BINARY} exec -- systemctl show -p ActiveEnterTimestampMonotonic --value {unit}")
    return result.stdout.strip() if result.returncode == 0 else ""


def validate_isolation_soft_reboot() -> None:
    """Assert NodeReboot restarts the node stack only: the kubelet of the node
    stack was restarted, the Node returns Ready and the mode is unchanged. In
    none mode the host boot ID must not change. A NodeReboot that did nothing
    leaves the Node Ready, so readiness alone proves nothing; the kubelet start
    marker must change."""
    mode = isolation_mode()
    host_boot_before = ssh_capture("cat /proc/sys/kernel/random/boot_id").strip()
    marker_before = node_stack_start_marker()
    if not marker_before:
        die("cannot read the kubelet start marker of the node stack before NodeReboot")
    name = f"e2e-isolation-reboot-{int(time.time())}"
    run_quiet([KUBECTL, "delete", _machine_operation_resource(), name, "--ignore-not-found"], check=False)
    create_machine_operation(name, AGENT_MACHINE_NAME, "NodeReboot")
    wait_for_machine_operation_complete(name)
    wait_for_node_ready(AGENT_MACHINE_NAME)
    _wait_until(
        lambda: "" if (marker := node_stack_start_marker()) and marker != marker_before
        else f"NodeReboot did not restart the kubelet of the node stack: start marker still {marker!r}",
        120)
    if mode == "none":
        for unit in NONE_UNITS:
            ssh_cmd(f"sudo systemctl is-active {unit}")
        if ssh_capture("cat /proc/sys/kernel/random/boot_id").strip() != host_boot_before:
            die("NodeReboot rebooted the host; it must restart only the node stack")
    if applied_isolation() != mode:
        die(f"NodeReboot changed the isolation mode away from {mode}")
    log(f"Soft reboot passed in {mode} mode")


def validate_node_stack_removed() -> None:
    """Assert reset removed the node stack of the mode under test."""
    mode = isolation_mode()
    if mode == "nspawn":
        log("Verifying nspawn machines are stopped on VM...")
        for nspawn_name in NSPAWN_MACHINE_NAMES:
            result = subprocess.run(
                ["ssh", *SSH_OPTS, SSH_TARGET,
                 f"sudo machinectl show {nspawn_name}"],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            if result.returncode == 0:
                die(f"nspawn machine '{nspawn_name}' is still running after reset")
            log(f"nspawn machine '{nspawn_name}' is not running")
        return
    if mode == "none":
        leftovers = present_on_host([
            NONE_NODE_BASE,
            *[f"/etc/systemd/system/{unit}" for unit in NONE_UNITS],
        ])
    elif mode == "container":
        # Reset destroys each slot (container.Backend.Destroy): its unit,
        # bundle, rootfs and bpffs mount.
        leftovers = present_on_host([
            path
            for slot in NSPAWN_MACHINE_NAMES
            for path in (f"{CONTAINER_ROOT_BASE}/{slot}", f"{CONTAINER_BUNDLE_BASE}/{slot}",
                         f"/etc/systemd/system/unbounded-node-{slot}.service", f"{CONTAINER_BPFFS_BASE}/{slot}")
        ])
    else:
        die(f"no node stack removal check for isolation mode {mode!r}")
    if leftovers:
        die(f"reset left {mode} node stack artifacts on the host: {leftovers}")
    log(f"{mode} node stack is gone after reset")


# Each nspawn machine sees its own bpffs at /sys/fs/bpf, mounted on the host at
# /run/bpffs/<machine> (the machine's service override). Each container slot
# has the same layout.
NODE_BPFFS_BASE = "/run/bpffs"


def bpffs_sentinel_script() -> str:
    """Shell that makes a sentinel in the bpffs at /sys/fs/bpf of the node
    stack. A directory is a bpffs object of its own, so this needs neither
    bpftool (the node image ships only the kernel-versioned wrapper, which
    fails on a host whose kernel has no matching linux-tools) nor any BPF
    program."""
    sentinel = f"/sys/fs/bpf/{BPFFS_SENTINEL}"
    return (f"mountpoint -q /sys/fs/bpf && rm -rf {sentinel} && "
            f"mkdir {sentinel} && test -d {sentinel}")


def create_bpffs_sentinel(machine: str) -> None:
    """Make the sentinel in the bpffs of nspawn machine *machine*, and check
    it from the host too, at the machine's bpffs mount, so the check holds
    whatever runs the command in the machine."""
    log(f"Creating bpffs sentinel in nspawn machine '{machine}'...")
    machine_shell(machine, bpffs_sentinel_script())
    result = ssh_capture_quiet(f"sudo test -d {NODE_BPFFS_BASE}/{machine}/{BPFFS_SENTINEL}")
    if result.returncode != 0:
        die(f"the bpffs sentinel made in nspawn machine '{machine}' is not at "
            f"{NODE_BPFFS_BASE}/{machine} on the host")


def assert_bpffs_sentinel_absent(machine: str) -> None:
    """Assert nspawn machine *machine* has a bpffs of its own, without the
    sentinel the previous machine made. Checked on the host, for the same
    reason as create_bpffs_sentinel."""
    ssh_cmd(f"sudo mountpoint -q {NODE_BPFFS_BASE}/{machine}")
    result = ssh_capture_quiet(f"sudo test ! -e {NODE_BPFFS_BASE}/{machine}/{BPFFS_SENTINEL}")
    if result.returncode != 0:
        die(f"bpffs sentinel from previous machine is visible in '{machine}'")


def create_container_bpffs_sentinel(slot: str) -> None:
    """Make a sentinel in the bpffs of the running container slot, which the
    host mounts at /run/bpffs/<slot> and the container sees at /sys/fs/bpf."""
    log(f"Creating bpffs sentinel in container slot '{slot}'...")
    node_exec(bpffs_sentinel_script())
    ssh_cmd(f"sudo test -d {CONTAINER_BPFFS_BASE}/{slot}/{BPFFS_SENTINEL}")


def assert_container_bpffs_sentinel_absent(slot: str) -> None:
    """Assert the new container slot has its own bpffs, without the sentinel
    the previous slot pinned."""
    ssh_cmd(f"sudo mountpoint -q {CONTAINER_BPFFS_BASE}/{slot}")
    result = ssh_capture_quiet(f"sudo test ! -e {CONTAINER_BPFFS_BASE}/{slot}/{BPFFS_SENTINEL}")
    if result.returncode != 0:
        die(f"bpffs sentinel from the previous slot is visible in container slot '{slot}'")


def _b64(val: str) -> str:
    """Base64-encode a string (no newlines)."""
    return base64.b64encode(val.encode()).decode()


@dataclass(frozen=True)
class NodeConfig:
    name: str
    node_labels: dict[str, str]
    register_with_taints: list[str]
    node_ip: str = ""
    kubelet_configuration: dict[str, Any] = field(default_factory=dict)
    offline_artifacts_oci_ref: str = ""
    rootfs_oci_image: str = ""
    block_external_network: bool = False
    additional_host_mounts: tuple[dict[str, Any], ...] = ()
    additional_host_devices: tuple[str, ...] = ()
    validate_device_refresh_after_host_reboot: bool = False
    local_dns: bool = False
    path: str = ""


def load_node_config(
    path: str | None,
    offline_artifacts_oci_ref_override: str = "",
    offline_rootfs_oci_image_override: str = "",
) -> NodeConfig:
    """Load a node config variant from *path*, or return the default config."""
    if not path:
        return NodeConfig(
            name="default",
            node_labels={},
            register_with_taints=[],
            offline_artifacts_oci_ref=offline_artifacts_oci_ref_override,
            rootfs_oci_image=offline_rootfs_oci_image_override,
        )

    config_path = Path(path)
    if not config_path.is_absolute():
        config_path = REPO_ROOT / config_path

    try:
        cfg = json.loads(config_path.read_text())
    except Exception as exc:
        die(f"failed to read node config {config_path}: {exc}")

    if not isinstance(cfg, dict):
        die(f"node config {config_path} must contain a JSON object")

    name = cfg.get("name", config_path.stem)
    node_labels = cfg.get("nodeLabels", {})
    register_with_taints = cfg.get("registerWithTaints", [])
    node_ip = cfg.get("nodeIP", "")
    kubelet_configuration = cfg.get("kubeletConfiguration", {})
    offline_artifacts_oci_ref = offline_artifacts_oci_ref_override or cfg.get("offlineArtifactsOCIRef", "")
    rootfs_oci_image = offline_rootfs_oci_image_override or cfg.get("offlineRootfsOCIImage", "")
    block_external_network = cfg.get("blockExternalNetwork", False)
    additional_host_mounts = cfg.get("additionalHostMounts", [])
    additional_host_devices = cfg.get("additionalHostDevices", [])
    validate_device_refresh_after_host_reboot = cfg.get(
        "validateDeviceRefreshAfterHostReboot", False,
    )
    local_dns = cfg.get("localDNS", False)

    if not isinstance(name, str) or not name:
        die(f"node config {config_path} field 'name' must be a non-empty string")
    if not isinstance(node_labels, dict) or not all(
        isinstance(key, str) and isinstance(value, str)
        for key, value in node_labels.items()
    ):
        die(f"node config {config_path} field 'nodeLabels' must be an object of string values")
    if not isinstance(register_with_taints, list) or not all(
        isinstance(taint, str) for taint in register_with_taints
    ):
        die(f"node config {config_path} field 'registerWithTaints' must be a list of strings")
    if not isinstance(node_ip, str):
        die(f"node config {config_path} field 'nodeIP' must be a string")
    if not isinstance(kubelet_configuration, dict):
        die(f"node config {config_path} field 'kubeletConfiguration' must be an object")
    if not isinstance(offline_artifacts_oci_ref, str):
        die(f"node config {config_path} field 'offlineArtifactsOCIRef' must be a string")
    if not isinstance(rootfs_oci_image, str):
        die(f"node config {config_path} field 'offlineRootfsOCIImage' must be a string")
    if not isinstance(block_external_network, bool):
        die(f"node config {config_path} field 'blockExternalNetwork' must be a boolean")
    if not isinstance(additional_host_mounts, list) or not all(
        isinstance(m, dict)
        and isinstance(m.get("source", ""), str) and m.get("source", "")
        and isinstance(m.get("target", ""), str)
        and isinstance(m.get("readOnly", False), bool)
        for m in additional_host_mounts
    ):
        die(
            f"node config {config_path} field 'additionalHostMounts' must be a list of objects "
            f"with string 'source', optional string 'target', and optional bool 'readOnly'"
        )
    if not isinstance(local_dns, bool):
        die(f"node config {config_path} field 'localDNS' must be a boolean")
    if not isinstance(validate_device_refresh_after_host_reboot, bool):
        die(
            f"node config {config_path} field "
            f"'validateDeviceRefreshAfterHostReboot' must be a boolean"
        )
    if not isinstance(additional_host_devices, list) or not all(
        isinstance(d, str) and d for d in additional_host_devices
    ):
        die(
            f"node config {config_path} field 'additionalHostDevices' must be a list of "
            f"non-empty strings"
        )

    return NodeConfig(
        name=name,
        node_labels=dict(node_labels),
        register_with_taints=list(register_with_taints),
        node_ip=node_ip,
        kubelet_configuration=dict(kubelet_configuration),
        offline_artifacts_oci_ref=offline_artifacts_oci_ref,
        rootfs_oci_image=rootfs_oci_image,
        block_external_network=block_external_network,
        additional_host_mounts=tuple(dict(m) for m in additional_host_mounts),
        additional_host_devices=tuple(additional_host_devices),
        validate_device_refresh_after_host_reboot=validate_device_refresh_after_host_reboot,
        local_dns=local_dns,
        path=str(config_path),
    )


def expected_node_labels(node_config: NodeConfig) -> dict[str, str]:
    """Return labels configured for this e2e node variant."""
    return dict(node_config.node_labels)


def expected_node_taint_strings(node_config: NodeConfig) -> list[str]:
    """Return configured taint strings for this e2e node variant."""
    return list(node_config.register_with_taints)


def expected_node_ip(node_config: NodeConfig) -> str:
    """Return the expected Node InternalIP for this e2e node variant."""
    node_ip = node_config.node_ip
    if node_ip in ("$VM_IP", "${VM_IP}"):
        return VM_IP
    return node_ip or VM_IP


def expected_node_taints(node_config: NodeConfig) -> list[dict[str, str]]:
    """Return taints configured for this e2e node variant."""
    taints: list[dict[str, str]] = []
    for item in expected_node_taint_strings(node_config):
        if ":" not in item:
            die(f"invalid registerWithTaints entry {item!r}, expected key[=value]:Effect")
        body, effect = item.rsplit(":", 1)
        if "=" in body:
            key, value = body.split("=", 1)
        else:
            key, value = body, ""
        if not key or not effect:
            die(f"invalid registerWithTaints entry {item!r}, key and effect are required")
        taints.append({"key": key, "value": value, "effect": effect})
    return taints


def node_config_bootstrap_args(node_config: NodeConfig) -> list[str]:
    """Return manual-bootstrap flags for the active node config variant."""
    args: list[str] = []
    if node_config.node_ip:
        args.extend(["--node-ip", expected_node_ip(node_config)])
    if node_config.local_dns:
        args.append("--local-dns")
    for key, value in sorted(expected_node_labels(node_config).items()):
        args.extend(["--node-label", f"{key}={value}"])
    for taint in expected_node_taint_strings(node_config):
        args.extend(["--register-with-taint", taint])
    if node_config.rootfs_oci_image:
        args.extend(["--oci-image", node_config.rootfs_oci_image])
    if ISOLATION_MODE:
        args.extend(["--isolation", ISOLATION_MODE])
    if ISOLATION_MODE or EXPERIMENTAL_CONTAINER_ISOLATION:
        args.append("--experimental-container-isolation")
    for mount in node_config.additional_host_mounts:
        spec = mount["source"]
        if mount.get("target"):
            spec += ":" + mount["target"]
        if mount.get("readOnly"):
            spec += ":ro"
        args.extend(["--additional-host-mount", spec])
    for device in node_config.additional_host_devices:
        args.extend(["--additional-host-device", device])
    return args


def patch_agent_config(bootstrap_script: str, mutate: Callable[[dict], None]) -> str:
    """Rewrite the agent config JSON embedded in a generated bootstrap script."""
    start_marker = "cat > \"${UNBOUNDED_AGENT_CONFIG_FILE}\" <<'AGENT_CONFIG_EOF'\n"
    end_marker = "\nAGENT_CONFIG_EOF"
    prefix, separator, remainder = bootstrap_script.partition(start_marker)
    if not separator:
        die("generated bootstrap script does not contain the agent config heredoc")

    agent_config_json, separator, suffix = remainder.partition(end_marker)
    if not separator:
        die("generated bootstrap script has an unterminated agent config heredoc")

    try:
        agent_config = json.loads(agent_config_json)
        mutate(agent_config)
    except (KeyError, TypeError, json.JSONDecodeError) as exc:
        die(f"generated bootstrap script contains invalid agent config: {exc}")

    return prefix + start_marker + json.dumps(agent_config, indent=2) + end_marker + suffix


def inject_kubelet_configuration(bootstrap_script: str, node_config: NodeConfig) -> str:
    """Inject a scenario's kubelet configuration into generated agent config JSON."""
    if not node_config.kubelet_configuration:
        return bootstrap_script

    def set_kubelet_configuration(agent_config: dict) -> None:
        agent_config["Kubelet"]["Configuration"] = node_config.kubelet_configuration

    return patch_agent_config(bootstrap_script, set_kubelet_configuration)


def log_active_node_config(node_config: NodeConfig) -> None:
    """Log the active e2e node config variant."""
    labels = [f"{key}={value}" for key, value in sorted(expected_node_labels(node_config).items())]
    taints = expected_node_taint_strings(node_config)
    log(f"Agent e2e node config variant: {node_config.name}")
    log(f"  node ip: {expected_node_ip(node_config) if node_config.node_ip else '<default>'}")
    log(f"  node labels: {', '.join(labels) if labels else '<none>'}")
    log(f"  register-with-taints: {', '.join(taints) if taints else '<none>'}")
    kubelet_configuration = (
        json.dumps(node_config.kubelet_configuration, sort_keys=True)
        if node_config.kubelet_configuration
        else "<none>"
    )
    log(f"  kubelet configuration: {kubelet_configuration}")
    log(f"  offline artifacts OCI ref: {node_config.offline_artifacts_oci_ref or '<none>'}")
    log(f"  rootfs OCI image: {node_config.rootfs_oci_image or '<default>'}")
    log(f"  block external network: {node_config.block_external_network}")
    if node_config.additional_host_mounts:
        mounts = [
            f"{m['source']}" + (f":{m['target']}" if m.get("target") else "")
            + (" (ro)" if m.get("readOnly") else "")
            for m in node_config.additional_host_mounts
        ]
        log(f"  additional host mounts: {', '.join(mounts)}")
    else:
        log(f"  additional host mounts: <none>")
    if node_config.additional_host_devices:
        log(f"  additional host devices: {', '.join(node_config.additional_host_devices)}")
    else:
        log(f"  additional host devices: <none>")
    log(
        "  validate device refresh after host reboot: "
        f"{node_config.validate_device_refresh_after_host_reboot}"
    )


def _safe_name(value: str) -> str:
    """Return a DNS-label-safe name fragment for VM and node names."""
    safe = re.sub(r"[^a-z0-9-]+", "-", value.lower()).strip("-")
    return safe or "config"


def qemu_mac_address() -> str:
    """Return a stable, per-VM MAC address for the QEMU tap interface."""
    try:
        octets = [int(part) for part in VM_IP.split(".")]
        if len(octets) == 4 and all(0 <= part <= 255 for part in octets):
            return f"52:54:00:{octets[1]:02x}:{octets[2]:02x}:{octets[3]:02x}"
    except ValueError:
        pass

    digest = hashlib.sha256(f"{VM_NAME}-{VM_IP}".encode()).digest()
    return f"52:54:00:{digest[0]:02x}:{digest[1]:02x}:{digest[2]:02x}"


def discover_node_configs() -> list[NodeConfig]:
    """Load all node config scenario files in deterministic order."""
    configs: list[NodeConfig] = []
    for path in sorted(NODE_CONFIG_DIR.glob("*.json")):
        configs.append(load_node_config(str(path)))
    if not configs:
        die(f"No node config scenarios found in {NODE_CONFIG_DIR}")
    return configs


def scenario_env(node_config: NodeConfig, index: int) -> dict[str, str]:
    """Return per-scenario environment overrides for a parallel e2e node."""
    name = _safe_name(node_config.name)
    vm_name = f"{VM_NAME}-{name}"
    return {
        "VM_NAME": vm_name,
        "AGENT_MACHINE_NAME": vm_name,
        "E2E_SITE_NAME": f"{E2E_SITE_NAME}-{name}",
        "VM_IP": f"{VM_SUBNET}.{10 + index}",
        "VM_DIR": str(VM_DIR / name),
        "TAP_NAME": f"tap-e2e-{index}",
    }


def _machine_operation_resource() -> str:
    """Return the fully-qualified MachineOperation resource name."""
    return "machineoperations.v1alpha3.unbounded-cloud.io"


def create_machine_operation(
    name: str,
    machine_name: str,
    operation_kind: str,
    parameters: dict[str, str] | None = None,
    ttl_seconds: int | None = None,
) -> None:
    """Create a MachineOperation CR targeting *machine_name*."""

    spec: dict[str, Any] = {
        "machineRef": machine_name,
        "operationKind": operation_kind,
    }
    if ttl_seconds is not None:
        spec["ttlSecondsAfterFinished"] = ttl_seconds
    if parameters is not None:
        spec["parameters"] = parameters

    operation = {
        "apiVersion": "unbounded-cloud.io/v1alpha3",
        "kind": "MachineOperation",
        "metadata": {"name": name},
        "spec": spec,
    }

    log(f"Creating MachineOperation '{name}' ({operation_kind}) for '{machine_name}'...")
    kubectl(["apply", "-f", "-"], input=json.dumps(operation).encode())


def wait_for_machine_operation_complete(name: str, timeout_secs: int = 180) -> dict[str, Any]:
    """Wait for a MachineOperation to complete and return its JSON object."""

    log(f"Waiting for MachineOperation '{name}' to complete (timeout: {timeout_secs}s)...")
    elapsed = 0
    resource = _machine_operation_resource()
    last_phase = ""
    last_message = ""

    while elapsed < timeout_secs:
        result = subprocess.run(
            [KUBECTL, "get", resource, name, "-o", "json"],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            operation = json.loads(result.stdout)
            status = operation.get("status", {})
            phase = status.get("phase", "")
            message = status.get("message", "")
            if phase != last_phase or message != last_message:
                log(f"  MachineOperation phase={phase or '<empty>'}")
                last_phase = phase
                last_message = message
            if phase == "Complete":
                log(f"MachineOperation '{name}' completed after {elapsed}s")
                return operation
            if phase == "Failed":
                die(f"MachineOperation '{name}' failed: {message}")

        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) MachineOperation not complete yet")
        time.sleep(5)
        elapsed += 5

    subprocess.run([KUBECTL, "get", resource, name, "-o", "yaml"], check=False)
    dump_node_stack_diagnostics()
    die(f"Timed out waiting for MachineOperation '{name}' to complete after {timeout_secs}s")


def wait_for_machine_operation_failed(
    name: str,
    timeout_secs: int = 180,
    allow_complete_before_failure: bool = False,
) -> dict[str, Any]:
    """Wait for a MachineOperation to fail and return its JSON object."""

    log(f"Waiting for MachineOperation '{name}' to fail (timeout: {timeout_secs}s)...")
    elapsed = 0
    resource = _machine_operation_resource()
    last_phase = ""
    last_message = ""

    while elapsed < timeout_secs:
        result = subprocess.run(
            [KUBECTL, "get", resource, name, "-o", "json"],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            operation = json.loads(result.stdout)
            status = operation.get("status", {})
            phase = status.get("phase", "")
            message = status.get("message", "")
            if phase != last_phase or message != last_message:
                log(f"  MachineOperation phase={phase or '<empty>'}")
                last_phase = phase
                last_message = message
            if phase == "Failed":
                log(f"MachineOperation '{name}' failed after {elapsed}s")
                return operation
            if phase == "Complete" and not allow_complete_before_failure:
                die(f"MachineOperation '{name}' unexpectedly completed: {message}")

        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) MachineOperation not failed yet")
        time.sleep(5)
        elapsed += 5

    subprocess.run([KUBECTL, "get", resource, name, "-o", "yaml"], check=False)
    dump_node_stack_diagnostics()
    die(f"Timed out waiting for MachineOperation '{name}' to fail after {timeout_secs}s")


def node_boot_id(node_name: str) -> str:
    """Return the node boot ID reported by kubelet."""

    return kubectl_capture([
        "get", "node", node_name,
        "-o", "jsonpath={.status.nodeInfo.bootID}",
    ]).strip()


def node_kubelet_version(node_name: str) -> str:
    """Return the kubelet version reported by the Node object."""

    return kubectl_capture([
        "get", "node", node_name,
        "-o", "jsonpath={.status.nodeInfo.kubeletVersion}",
    ]).strip()


def restart_crashing_daemonset_pods(node_name: str, namespace: str, label: str) -> None:
    """Delete matching DaemonSet pods stuck in restart backoff on *node_name*."""

    result = subprocess.run(
        [KUBECTL, "get", "pods", "-n", namespace,
         "-l", label, "--field-selector", f"spec.nodeName={node_name}",
         "-o", "json"],
        capture_output=True, text=True,
    )
    if result.returncode != 0:
        return

    pods = json.loads(result.stdout).get("items", [])
    for pod in pods:
        pod_name = pod["metadata"]["name"]
        for container_status in pod.get("status", {}).get("containerStatuses", []):
            if container_status.get("ready"):
                continue
            waiting = container_status.get("state", {}).get("waiting", {})
            terminated = container_status.get("state", {}).get("terminated", {})
            restart_count = container_status.get("restartCount", 0)
            waiting_reason = waiting.get("reason")
            terminated_reason = terminated.get("reason")
            backoff_reasons = {"CrashLoopBackOff", "ImagePullBackOff", "ErrImagePull"}
            if restart_count >= 2 or waiting_reason in backoff_reasons:
                log(f"  Deleting unhealthy pod {pod_name} "
                    f"(restarts={restart_count}, waiting={waiting_reason or 'none'}, "
                    f"terminated={terminated_reason or 'none'}) to reset backoff")
                subprocess.run(
                    [KUBECTL, "delete", "pod", "-n", namespace, pod_name,
                     "--grace-period=0", "--force"],
                    capture_output=True, text=True,
                )


def wait_for_node_ready(node_name: str, timeout_secs: int = 120) -> None:
    """Wait until *node_name* reports Ready=True."""

    log(f"Waiting for node '{node_name}' to be Ready (timeout: {timeout_secs}s)...")
    elapsed = 0
    last_restart_attempt = 0
    while elapsed < timeout_secs:
        result = subprocess.run(
            [KUBECTL, "get", "node", node_name,
             "-o", "jsonpath={.status.conditions[?(@.type=='Ready')].status}"],
            capture_output=True, text=True,
        )
        status = result.stdout.strip() if result.returncode == 0 else "unknown"
        if status == "True":
            log(f"Node '{node_name}' is Ready after {elapsed}s")
            return
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) Node not yet Ready (status: {status})")
        if elapsed >= 30 and elapsed - last_restart_attempt >= 30:
            restart_crashing_daemonset_pods(node_name, "kube-system", "app=kindnet")
            last_restart_attempt = elapsed
        time.sleep(5)
        elapsed += 5

    kubectl(["describe", "node", node_name])
    die(f"Timed out waiting for node '{node_name}' to become Ready after {timeout_secs}s")


def wait_for_node_absent(node_name: str, timeout_secs: int = 120) -> None:
    """Wait until *node_name* no longer exists."""

    log(f"Waiting for node '{node_name}' to be deleted (timeout: {timeout_secs}s)...")
    elapsed = 0
    while elapsed < timeout_secs:
        ret = subprocess.run(
            [KUBECTL, "get", "node", node_name, "-o", "name"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        if ret.returncode != 0:
            log(f"Node '{node_name}' deleted after {elapsed}s")
            return
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) Node still present...")
        time.sleep(5)
        elapsed += 5

    kubectl(["get", "node", node_name, "-o", "wide"])
    die(f"Timed out waiting for node '{node_name}' to be deleted after {timeout_secs}s")


def wait_for_node_kubelet_version(
    node_name: str,
    expected_version: str,
    timeout_secs: int = 300,
) -> None:
    """Wait until *node_name* reports *expected_version* as kubeletVersion."""

    log(f"Waiting for node '{node_name}' kubeletVersion={expected_version}...")
    elapsed = 0
    last_version = ""
    while elapsed < timeout_secs:
        result = subprocess.run(
            [KUBECTL, "get", "node", node_name,
             "-o", "jsonpath={.status.nodeInfo.kubeletVersion}"],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            last_version = result.stdout.strip()
            if last_version == expected_version:
                log(f"Node kubeletVersion reached {expected_version} after {elapsed}s")
                return
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) kubeletVersion={last_version or '<unavailable>'}")
        time.sleep(5)
        elapsed += 5

    kubectl(["describe", "node", node_name])
    die(f"Timed out waiting for kubeletVersion={expected_version}; last={last_version!r}")


def wait_for_node_boot_id_change(node_name: str, previous_boot_id: str, timeout_secs: int = 120) -> str:
    """Wait for kubelet to report a different node boot ID."""

    log(f"Waiting for node '{node_name}' boot ID to change (timeout: {timeout_secs}s)...")
    elapsed = 0
    while elapsed < timeout_secs:
        current_boot_id = node_boot_id(node_name)
        if current_boot_id and current_boot_id != previous_boot_id:
            log(f"Node boot ID changed: {previous_boot_id} -> {current_boot_id}")
            return current_boot_id
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) Node boot ID unchanged: {current_boot_id or '<empty>'}")
        time.sleep(5)
        elapsed += 5

    kubectl(["describe", "node", node_name])
    die(f"Timed out waiting for node '{node_name}' boot ID to change after {timeout_secs}s")


def wait_for_node_reboot_event(node_name: str, boot_id: str, timeout_secs: int = 120) -> None:
    """Wait for the Kubernetes Node Rebooted event for *boot_id*."""

    log(f"Waiting for Node Rebooted event for boot ID '{boot_id}'...")
    elapsed = 0
    while elapsed < timeout_secs:
        result = subprocess.run(
            [
                KUBECTL, "get", "events",
                "--field-selector", f"involvedObject.kind=Node,involvedObject.name={node_name},reason=Rebooted",
                "-o", "json",
            ],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            events = json.loads(result.stdout).get("items", [])
            for event in events:
                message = event.get("message", "")
                if boot_id in message:
                    log("Observed Node Rebooted event")
                    return

        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) Rebooted event not observed yet")
        time.sleep(5)
        elapsed += 5

    kubectl(["get", "events", "--field-selector", f"involvedObject.kind=Node,involvedObject.name={node_name}",
             "--sort-by=.lastTimestamp"])
    die(f"Timed out waiting for Node Rebooted event for '{node_name}' boot ID '{boot_id}'")


def host_root_state() -> str:
    """Return what the host root is on the VM: absent, dir, moving (a dir whose
    move from the legacy root has not finished), link:<target>, or other."""

    return ssh_capture(
        f"sudo sh -c 'r={HOST_ROOT}; "
        'if [ -L "$r" ]; then echo "link:$(readlink "$r")"; '
        'elif [ -e "$r/.moving" ]; then echo moving; '
        'elif [ -d "$r" ]; then echo dir; '
        'elif [ -e "$r" ]; then echo other; '
        "else echo absent; fi'"
    ).strip()


def _resolve_daemon_link(path: str) -> str:
    """Return a command that resolves *path*, one of the daemon links, under the
    legacy root on a host installed before the host root that this build has
    not run on yet. readlink -f fails there, because the host root is missing.
    """

    legacy = LEGACY_HOST_ROOT + path.removeprefix(HOST_ROOT)
    return "sudo sh -c " + shlex.quote(f"readlink -f {path} || readlink -f {legacy}")


def read_daemon_current_target() -> str:
    """Return the target path of the host daemon current binary symlink."""

    return ssh_capture(_resolve_daemon_link(DAEMON_BINARY_CURRENT)).strip()


def read_daemon_last_good_target() -> str:
    """Return the target path of the host daemon last-good binary symlink."""

    return ssh_capture(_resolve_daemon_link(DAEMON_BINARY_LAST_GOOD)).strip()


def wait_for_daemon_current_target(expected_target: str, timeout_secs: int = 180) -> None:
    """Wait for the daemon current symlink to point to *expected_target*."""

    log(f"Waiting for daemon current symlink to point to {expected_target}...")
    elapsed = 0
    last_target = ""
    while elapsed < timeout_secs:
        result = subprocess.run(
            ["ssh", *SSH_OPTS, SSH_TARGET, _resolve_daemon_link(DAEMON_BINARY_CURRENT)],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            last_target = result.stdout.strip()
            if last_target == expected_target:
                log(f"Daemon current symlink restored after {elapsed}s")
                return
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) daemon current target={last_target or '<unavailable>'}")
        time.sleep(5)
        elapsed += 5

    die(f"Timed out waiting for daemon current target {expected_target}; last={last_target!r}")


def wait_for_daemon_active(timeout_secs: int = 180) -> None:
    """Wait for unbounded-agent-daemon.service to be active on the VM."""

    log("Waiting for unbounded-agent-daemon.service to be active...")
    elapsed = 0
    last_status = ""
    while elapsed < timeout_secs:
        result = subprocess.run(
            ["ssh", *SSH_OPTS, SSH_TARGET,
             "sudo systemctl is-active unbounded-agent-daemon.service"],
            capture_output=True, text=True,
        )
        last_status = result.stdout.strip() or result.stderr.strip()
        if result.returncode == 0 and last_status == "active":
            log(f"unbounded-agent-daemon.service is active after {elapsed}s")
            return
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) daemon status={last_status or '<empty>'}")
        time.sleep(5)
        elapsed += 5

    subprocess.run(["ssh", *SSH_OPTS, SSH_TARGET,
                    "sudo systemctl status unbounded-agent-daemon.service --no-pager"], check=False)
    die(f"Timed out waiting for daemon to become active; last status={last_status!r}")


def check_reset_failed() -> None:
    """Reset the daemon's start-limit budget between upgrade scenarios. Azure
    Container Linux refuses it for a sudo'd SSH session, which there only risks
    scenarios sharing a budget."""
    reset = ssh_capture_quiet("sudo systemctl reset-failed unbounded-agent-daemon.service")
    if reset.returncode == 0:
        return
    if host_image().provisioning != "ignition":
        die(f"could not reset the daemon start-limit budget: {reset.stderr.strip()}")
    # Visible in the log, so a failure that only happens once scenarios share
    # the budget can be traced to it.
    warn(f"could not reset the daemon start-limit budget; the next scenario shares it: {reset.stderr.strip()}")


def _serve_agent_upgrade_tarball(tarball: Path, operation_name: str, expect_complete: bool = True) -> dict[str, Any]:
    """Serve *tarball* to the VM, create AgentUpgrade, and wait for it."""

    runner_ip = VM_GATEWAY
    agent_url = f"http://{runner_ip}:{SERVE_PORT}/{tarball.name}"
    digest = hashlib.sha256(tarball.read_bytes()).hexdigest()
    log(f"Starting HTTP file server on {runner_ip}:{SERVE_PORT} for {tarball.name}...")
    handler = _make_handler(str(tarball.parent))
    httpd = HTTPServer((runner_ip, SERVE_PORT), handler)
    server_thread = Thread(target=httpd.serve_forever, daemon=True)
    server_thread.start()
    try:
        log(f"Verifying VM can reach agent upgrade URL: {agent_url}")
        ssh_cmd(f"curl -fsSL --connect-timeout 10 -o /dev/null {agent_url}")
        # Each scenario intentionally restarts or fails the daemon. Isolate its
        # systemd start-limit budget so the candidate under test gets the
        # configured retries before recovery runs.
        check_reset_failed()
        run_quiet([KUBECTL, "delete", _machine_operation_resource(), operation_name,
                   "--ignore-not-found"], check=False)
        create_machine_operation(
            operation_name,
            AGENT_MACHINE_NAME,
            "AgentUpgrade",
            parameters={"downloadURL": agent_url, "sha256": digest},
        )
        if expect_complete:
            return wait_for_machine_operation_complete(operation_name)
        return wait_for_machine_operation_failed(operation_name)
    finally:
        httpd.shutdown()


def _build_agent_upgrade_tarball(tarball: Path) -> None:
    """Build the current repo agent binary and package it as a working upgrade tarball.

    It holds only the agent: the migration suite has the legacy release's
    daemon install it, and agents before the fix for #1093 reject any other
    file in the archive.
    """

    build_dir = tarball.parent / "agent-upgrade-good"
    shutil.rmtree(build_dir, ignore_errors=True)
    build_dir.mkdir(parents=True)
    run(["go", "build", "-o", str(build_dir / "unbounded-agent"),
         str(REPO_ROOT / "cmd" / "agent" / "main.go")],
        env={**os.environ, "GOOS": "linux", "GOARCH": "amd64"})
    run(["tar", "-czf", str(tarball), "-C", str(build_dir), "unbounded-agent"])


def _build_failing_agent_tarball(tarball: Path) -> None:
    """Package a deliberately failing executable as an agent upgrade tarball."""

    _build_script_agent_tarball(
        tarball,
        "agent-upgrade-bad",
        "#!/bin/sh\n"
        "echo failing upgraded agent >&2\n"
        "exit 42\n",
    )


def _build_daemon_failing_agent_tarball(tarball: Path) -> None:
    """Package an executable that passes verification but fails as the daemon.

    It answers version and supports-isolation, which is all verification runs
    (the second only on a host that is not in nspawn mode), so the failure
    comes from the daemon.
    """

    _build_script_agent_tarball(
        tarball,
        "agent-upgrade-daemon-bad",
        "#!/bin/sh\n"
        "if [ \"${1:-}\" = \"version\" ]; then\n"
        "    echo unbounded-agent e2e-daemon-failing\n"
        "    exit 0\n"
        "fi\n"
        "if [ \"${1:-}\" = \"supports-isolation\" ]; then\n"
        "    exit 0\n"
        "fi\n"
        "echo failing upgraded agent daemon >&2\n"
        "exit 42\n",
    )


def _build_script_agent_tarball(tarball: Path, build_name: str, script: str) -> None:
    """Package script content as the agent binary in an upgrade tarball."""

    build_dir = tarball.parent / build_name
    shutil.rmtree(build_dir, ignore_errors=True)
    build_dir.mkdir(parents=True)
    agent_path = build_dir / "unbounded-agent"
    agent_path.write_text(script)
    agent_path.chmod(0o755)
    run(["tar", "-czf", str(tarball), "-C", str(build_dir), "unbounded-agent"])


# ---------------------------------------------------------------------------
# create-vm / recreate-vm helpers
# ---------------------------------------------------------------------------
def _stop_qemu_by_pid_file(pid_file: Path, vm_name: str) -> None:
    if not pid_file.exists():
        return

    pid = int(pid_file.read_text().strip())
    try:
        os.kill(pid, 0)
        log(f"Stopping VM '{vm_name}' (PID: {pid})...")
        os.kill(pid, 15)
        time.sleep(2)
        try:
            os.kill(pid, 0)
            log("Force killing VM...")
            os.kill(pid, 9)
        except OSError:
            pass  # already exited after SIGTERM
    except OSError:
        pass  # already gone
    pid_file.unlink(missing_ok=True)


def _stop_qemu() -> None:
    """Stop the QEMU VM process if it is running."""
    _stop_qemu_by_pid_file(VM_DIR / f"{VM_NAME}.pid", VM_NAME)


@dataclass(frozen=True)
class HostImage:
    url: str
    file_name: str
    backing_format: str
    sudo_group: str
    packages: list[str]
    network_interface: str = "ens3"
    write_files: str = ""
    pre_marker_commands: list[str] | None = None

    # The account the harness connects as. Cloud images conventionally carry a
    # distro-named user; an image provisioned by Ignition gets whichever user
    # its own config creates.
    ssh_user: str = "ubuntu"

    # How the host is configured before it is reachable. "cloud-init" seeds a
    # NoCloud ISO as a second drive. "ignition" boots the image's own UKI and
    # seeds an Ignition config, which is the only first-boot mechanism the
    # immutable Flatcar-derived images implement.
    provisioning: str = "cloud-init"

    # Published digest of the image, verified after download. Empty for the
    # public mirrors, which publish no digest alongside the image.
    sha256: str = ""

    # Credential needed to read the image, for sources that are not public.
    auth: str = ""

    # A shared gallery image version to export, for an image that is published
    # nowhere it can be downloaded from; see export_gallery_image.
    gallery: str = ""


def host_image() -> HostImage:
    """Return the selected host image.

    Deliberately not cached. Tests select a host by patching HOST_BASE_OS, and
    a cache here silently returns whichever image was resolved first, so they
    render the wrong distro and fail somewhere unrelated. The expensive part is
    the manifest lookup, which is cached where it happens.
    """
    if HOST_BASE_OS == "ubuntu2404":
        return HostImage(
            url=HOST_IMAGE_URL
            or "https://cloud-images.ubuntu.com/minimal/releases/noble/release/ubuntu-24.04-minimal-cloudimg-amd64.img",
            file_name="ubuntu-cloud-amd64.img",
            backing_format="qcow2",
            sudo_group="sudo",
            packages=["curl", "jq", "apt-transport-https", "ca-certificates", "net-tools"],
            write_files=ubuntu_netplan_write_files(),
            pre_marker_commands=["netplan apply"],
        )
    if HOST_BASE_OS == "ubuntu2604":
        return HostImage(
            url=HOST_IMAGE_URL
            or "https://cloud-images.ubuntu.com/minimal/releases/resolute/release/ubuntu-26.04-minimal-cloudimg-amd64.img",
            file_name="ubuntu-26.04-minimal-cloudimg-amd64.img",
            backing_format="qcow2",
            sudo_group="sudo",
            packages=["curl", "jq", "apt-transport-https", "ca-certificates", "net-tools"],
            write_files=ubuntu_netplan_write_files(),
            pre_marker_commands=["netplan apply"],
        )
    if HOST_BASE_OS == "fedora":
        return HostImage(
            url=HOST_IMAGE_URL
            or "https://download.fedoraproject.org/pub/fedora/linux/releases/44/Cloud/x86_64/images/Fedora-Cloud-Base-Generic-44-1.7.x86_64.qcow2",
            file_name="fedora-cloud-amd64.qcow2",
            backing_format="qcow2",
            sudo_group="wheel",
            packages=["curl", "jq", "ca-certificates", "net-tools"],
        )
    if HOST_BASE_OS in {"almalinux9", "almalinux10"}:
        version = HOST_BASE_OS.removeprefix("almalinux")
        return HostImage(
            url=HOST_IMAGE_URL
            or f"https://repo.almalinux.org/almalinux/{version}/cloud/x86_64/images/"
            f"AlmaLinux-{version}-GenericCloud-latest.x86_64.qcow2",
            file_name=f"almalinux-{version}-cloud-amd64.qcow2",
            backing_format="qcow2",
            sudo_group="wheel",
            packages=["curl", "jq", "ca-certificates", "net-tools"],
            network_interface="eth0",
        )

    if HOST_BASE_OS == "acl":
        return acl_host_image()

    die(
        f"Unsupported HOST_BASE_OS {HOST_BASE_OS!r}; "
        "expected ubuntu2404, ubuntu2604, fedora, almalinux9, almalinux10, "
        "or acl"
    )


# Azure Container Linux publishes no image to a public mirror. ACL_IMAGE_SOURCE
# chooses where the harness gets one:
#
#   gallery   (default) the Azure build of the image in a shared compute
#             gallery, exported through a temporary managed disk; see
#             export_gallery_image.
#   manifest  the generic build in the storage account that builds it, through
#             a manifest that names the blob, its size and its sha256.
#
# HOST_IMAGE_PATH, a local file, takes precedence over both.
ACL_IMAGE_SOURCES = ("gallery", "manifest")
ACL_IMAGE_SOURCE = os.environ.get("ACL_IMAGE_SOURCE", "gallery")

# The gallery source. The version is "latest" unless ACL_IMAGE_VERSION pins one;
# resolve-host-image exports the one it resolved, so CI uses one per job. The
# image is replicated to one region, which is where the disk has to be made.
ACL_IMAGE_GALLERY_IMAGE = os.environ.get(
    "ACL_IMAGE_GALLERY_IMAGE",
    "/SharedGalleries/b3e01d89-bd55-414f-bbb4-cdfeb2628caa-ACL/Images/acl-1es-eval",
)
ACL_IMAGE_GALLERY_LOCATION = os.environ.get("ACL_IMAGE_GALLERY_LOCATION", "westus2")
ACL_IMAGE_VERSION = os.environ.get("ACL_IMAGE_VERSION", "")
# Where the export's temporary disk is created, and the subscription to use if
# not the az default.
ACL_IMAGE_RESOURCE_GROUP = os.environ.get("ACL_IMAGE_RESOURCE_GROUP", "")
ACL_IMAGE_SUBSCRIPTION = os.environ.get("ACL_IMAGE_SUBSCRIPTION", "")
ACL_GALLERY_IMAGE_PATTERN = re.compile(r"/SharedGalleries/([^/]+)/Images/([^/]+)")

# The manifest source.
ACL_IMAGE_MANIFEST_URL = os.environ.get(
    "ACL_IMAGE_MANIFEST_URL",
    "https://aksflexaclimagestme.blob.core.windows.net/images/latest.json",
)
ACL_IMAGE_BUILD_ID = os.environ.get("ACL_IMAGE_BUILD_ID", "")
# Set together, these name the image directly and the manifest is not read.
# resolve-host-image exports them, so CI resolves the manifest once per job.
ACL_IMAGE_URL = os.environ.get("ACL_IMAGE_URL", "")
ACL_IMAGE_SHA256 = os.environ.get("ACL_IMAGE_SHA256", "")
ACL_BUILD_ID_PATTERN = re.compile(r"[A-Za-z0-9._-]+")
# The storage token is sent to the image URL, so it has to be the storage
# service, and both values are written to $GITHUB_ENV, one per line.
ACL_IMAGE_HOST_SUFFIX = ".blob.core.windows.net"
SHA256_PATTERN = re.compile(r"[0-9a-fA-F]{64}")


def acl_host_image() -> HostImage:
    """Return the Azure Container Linux host image.

    /usr, /usr/local included, is a read-only dm-verity image with no package
    manager, so the image carries everything the agent needs, and an agent
    released before the host root cannot be installed. /opt is writable.
    """
    path = os.environ.get("HOST_IMAGE_PATH", "")
    if path:
        # A local file wins, so a developer can run against an image that is not
        # published yet without editing anything.
        if not Path(path).is_file():
            die(f"HOST_IMAGE_PATH does not exist: {path}")
        url, file_name, digest = f"file://{Path(path).resolve()}", Path(path).name, ""
    else:
        # Filled in by resolved_host_image: naming the image needs a lookup,
        # and host_image is called at import.
        url, file_name, digest = "", "", ""

    return HostImage(
        url=url,
        file_name=file_name,
        backing_format="qcow2",
        # The image's own Ignition config creates core and puts it in sudo.
        sudo_group="sudo",
        ssh_user="core",
        packages=[],
        provisioning="ignition",
        sha256=digest,
    )


def acl_image_source() -> str:
    """Return the configured source, refusing settings that belong to the
    other one: they would otherwise be ignored, and the run would boot an
    image other than the one asked for."""
    if ACL_IMAGE_SOURCE not in ACL_IMAGE_SOURCES:
        die(f"ACL_IMAGE_SOURCE={ACL_IMAGE_SOURCE!r} is not one of {', '.join(ACL_IMAGE_SOURCES)}")
    if ACL_IMAGE_SOURCE == "gallery" and any((ACL_IMAGE_URL, ACL_IMAGE_SHA256, ACL_IMAGE_BUILD_ID)):
        die("ACL_IMAGE_URL, ACL_IMAGE_SHA256 and ACL_IMAGE_BUILD_ID select a manifest build; "
            "set ACL_IMAGE_SOURCE=manifest to use them")
    if ACL_IMAGE_SOURCE == "manifest" and ACL_IMAGE_VERSION:
        die("ACL_IMAGE_VERSION selects a gallery version; set ACL_IMAGE_SOURCE=gallery to use it")

    return ACL_IMAGE_SOURCE


# Compute api-version for sharedGalleries lookups, pinned to one Azure lists as
# supported in every region rather than whatever the runner's az CLI defaults to.
ACL_SHARED_GALLERY_API_VERSION = "2024-03-03"


def acl_gallery_image() -> tuple[str, str]:
    """Return the gallery's unique name and the image definition."""
    match = ACL_GALLERY_IMAGE_PATTERN.fullmatch(ACL_IMAGE_GALLERY_IMAGE)
    if not match:
        die(f"ACL_IMAGE_GALLERY_IMAGE={ACL_IMAGE_GALLERY_IMAGE!r} is not "
            "/SharedGalleries/<gallery>/Images/<image>")
        raise AssertionError("unreachable")

    return match.group(1), match.group(2)


@functools.cache
def acl_gallery_version() -> str:
    """Return the gallery image version to boot: ACL_IMAGE_VERSION, or the one
    "latest" names now. It names the image file in VM_DIR, so a newer version
    is picked up without a code change and never masked by an earlier export."""
    version = ACL_IMAGE_VERSION
    if not version:
        gallery, image = acl_gallery_image()
        # az rest with a pinned api-version, not az sig image-version
        # show-shared: newer az CLIs call an api-version that Azure has not
        # rolled out for sharedGalleries in every region, which fails with
        # NoRegisteredProviderFound. The service resolves "latest" itself.
        subscription = urllib.parse.quote(ACL_IMAGE_SUBSCRIPTION, safe="") or "{subscriptionId}"
        path = "/".join(urllib.parse.quote(part, safe="") for part in (
            ACL_IMAGE_GALLERY_LOCATION, "sharedGalleries", gallery, "images", image, "versions", "latest"))
        version = acl_az([
            "rest", "--method", "get",
            "--url", f"https://management.azure.com/subscriptions/{subscription}/providers/"
                     f"Microsoft.Compute/locations/{path}?api-version={ACL_SHARED_GALLERY_API_VERSION}",
            "--query", "name", "-o", "tsv",
        ], subscription=False)
        log(f"Azure Container Linux gallery version {version} is the latest of {ACL_IMAGE_GALLERY_IMAGE}")

    _check_acl_build_id(version, "ACL_IMAGE_VERSION" if ACL_IMAGE_VERSION else "the gallery's latest version")

    return version


def acl_az(args: list[str], subscription: bool = True) -> str:
    """Run az for the gallery source and return its output. A failure reports
    az's own error, which never holds a SAS: only grant-access prints one, to
    stdout."""
    try:
        return capture(_acl_az_command(args, subscription))
    except subprocess.CalledProcessError as exc:
        die(f"az {' '.join(args[:3])} failed (exit {exc.returncode}): {(exc.stderr or '').strip()[-2000:]}")
        raise AssertionError("unreachable") from exc


def _acl_az_command(args: list[str], subscription: bool = True) -> list[str]:
    """az rest takes no --subscription; its URL names the subscription."""
    if not subscription:
        return ["az", *args, "--only-show-errors"]
    subscription = ["--subscription", ACL_IMAGE_SUBSCRIPTION] if ACL_IMAGE_SUBSCRIPTION else []
    return ["az", *args, *subscription, "--only-show-errors"]


@functools.cache
def acl_image_from_manifest() -> tuple[str, str, str]:
    """Resolve the image URL, file name, and digest.

    By default the published manifest is followed, so a refreshed image is
    picked up without a code change. ACL_IMAGE_URL, ACL_IMAGE_SHA256 and
    ACL_IMAGE_BUILD_ID together pin a build instead and skip the manifest.
    ACL_IMAGE_BUILD_ID alone only checks that the manifest still publishes that
    build.
    """
    pinned = [ACL_IMAGE_URL, ACL_IMAGE_SHA256]
    if any(pinned):
        if not all(pinned) or not ACL_IMAGE_BUILD_ID:
            die("ACL_IMAGE_URL, ACL_IMAGE_SHA256 and ACL_IMAGE_BUILD_ID must be set together")
        _check_acl_build_id(ACL_IMAGE_BUILD_ID, "ACL_IMAGE_BUILD_ID")
        _check_acl_image(ACL_IMAGE_URL, ACL_IMAGE_SHA256, "ACL_IMAGE_URL and ACL_IMAGE_SHA256")
        return ACL_IMAGE_URL, f"acl-{ACL_IMAGE_BUILD_ID}.qcow2", ACL_IMAGE_SHA256

    manifest = json.loads(http_get(ACL_IMAGE_MANIFEST_URL, auth="azure-storage"))
    qcow2 = manifest.get("qcow2", {})

    build = manifest.get("build_id")
    _check_acl_build_id(build, f"{ACL_IMAGE_MANIFEST_URL} build_id")
    if ACL_IMAGE_BUILD_ID and ACL_IMAGE_BUILD_ID != build:
        die(f"ACL_IMAGE_BUILD_ID={ACL_IMAGE_BUILD_ID} but the manifest publishes {build!r}; "
            "pin that build with ACL_IMAGE_URL and ACL_IMAGE_SHA256, or clear the override")

    url = qcow2.get("url", "")
    digest = qcow2.get("sha256", "")
    if not url or not digest:
        die(f"{ACL_IMAGE_MANIFEST_URL} does not name a qcow2 url and sha256")
    _check_acl_image(url, digest, ACL_IMAGE_MANIFEST_URL)

    # Named for the build so a refreshed image does not reuse a file an earlier
    # local run left in VM_DIR.
    log(f"Azure Container Linux build {build} ({qcow2.get('size', 0)} bytes, sha256 {digest[:12]})")

    return url, f"acl-{build}.qcow2", digest


def _check_acl_build_id(build: object, source: str) -> None:
    """The build names the image file, so it has to be a plain name."""
    if not isinstance(build, str) or not ACL_BUILD_ID_PATTERN.fullmatch(build):
        die(f"{source} {build!r} is not a build id")


def _check_acl_image(url: object, digest: object, source: str) -> None:
    """The image URL gets the storage token, so it has to be an https URL on
    Azure Blob Storage, and it and the digest go into $GITHUB_ENV, where a line
    break would set another variable for every later step."""
    if not isinstance(url, str) or any(c.isspace() or not c.isprintable() for c in url):
        die(f"{source} image url {url!r} is not a single printable URL")
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme != "https" or not (parsed.hostname or "").endswith(ACL_IMAGE_HOST_SUFFIX):
        die(f"{source} image url {url!r} is not an https URL on *{ACL_IMAGE_HOST_SUFFIX}")
    if not isinstance(digest, str) or not SHA256_PATTERN.fullmatch(digest):
        die(f"{source} image sha256 {digest!r} is not 64 hex characters")


def resolve_host_image() -> None:
    """Resolve the Azure Container Linux image once and export it.

    In GitHub Actions it is written to $GITHUB_ENV, so every later e2e.py
    process in the job uses the same build or gallery version instead of
    resolving it again. CI downloads or exports the image on every run rather
    than caching it, since a pull request from a fork can restore the base
    branch's Actions caches.
    """
    if HOST_BASE_OS != "acl":
        die("resolve-host-image only applies to HOST_BASE_OS=acl")

    if acl_image_source() == "gallery":
        version = acl_gallery_version()
        exports = f"ACL_IMAGE_SOURCE=gallery\nACL_IMAGE_VERSION={version}\n"
    else:
        url, file_name, digest = acl_image_from_manifest()
        build = file_name.removeprefix("acl-").removesuffix(".qcow2")
        exports = (f"ACL_IMAGE_SOURCE=manifest\nACL_IMAGE_URL={url}\n"
                   f"ACL_IMAGE_SHA256={digest}\nACL_IMAGE_BUILD_ID={build}\n")

    github_env = os.environ.get("GITHUB_ENV", "")
    if github_env:
        with open(github_env, "a", encoding="utf-8") as env_file:
            env_file.write(exports)
    else:
        print(exports, end="")


def ubuntu_netplan_write_files() -> str:
    return textwrap.dedent(f"""\
        write_files:
          - path: /etc/netplan/99-static.yaml
            content: |
              network:
                version: 2
                ethernets:
                  ens3:
                    addresses:
                      - {VM_IP}/24
                    routes:
                      - to: default
                        via: {VM_GATEWAY}
                    nameservers:
                      addresses:
                        - 8.8.8.8
                        - 8.8.4.4
            permissions: "0600"
    """)


def resolved_host_image() -> HostImage:
    """Return the host image with its source filled in, which only the places
    that fetch or open the image need."""
    image = host_image()
    if image.url:
        return image

    if acl_image_source() == "gallery":
        version = acl_gallery_version()
        return replace(image, file_name=f"acl-gallery-{version}.qcow2",
                       gallery=f"{ACL_IMAGE_GALLERY_IMAGE}/Versions/{version}")

    url, file_name, digest = acl_image_from_manifest()

    # The account disables anonymous access and shared keys alike, so the
    # image needs a token as well as the manifest.
    return replace(image, url=url, file_name=file_name, sha256=digest, auth="azure-storage")


# The SSH user is a property of the image, but SSH_TARGET is referenced as a
# module constant throughout. Rebind it once the image is known, rather than
# threading an image argument through every call site that needs it.
#
# This sits below host_image and everything it calls, because it runs at import.
VM_SSH_USER = os.environ.get("VM_SSH_USER", "") or host_image().ssh_user
SSH_TARGET = f"{VM_SSH_USER}@{VM_IP}"


def yaml_list(items: list[str], indent: str) -> str:
    return "\n".join(f"{indent}- {item}" for item in items)


def _cloud_init_user_data(image: HostImage, ssh_pub_key: str) -> str:
    packages = yaml_list(image.packages, "  ")
    commands = [*(image.pre_marker_commands or []), "mkdir -p /etc/agent"]
    if HOST_BASE_OS == "almalinux10":
        commands.extend(['dnf install -y "kernel-modules-extra-$(uname -r)"',
                         "modprobe nft_compat", "modprobe xt_conntrack", "modprobe xt_comment"])
    preparation = "\n".join(["set -eu", *commands,
                              "printf 'provisioned=true\\n' > /etc/agent/provisioned",
                              "echo 'cloud-init: done'"])
    runcmd = "  - |\n" + "\n".join("    " + line for line in preparation.splitlines())
    write_files = image.write_files.rstrip()
    write_files_block = f"\n{write_files}\n" if write_files else ""

    return (
        f"#cloud-config\n"
        f"users:\n"
        f"  - name: {VM_SSH_USER}\n"
        f"    sudo: ALL=(ALL) NOPASSWD:ALL\n"
        f"    shell: /bin/bash\n"
        f"    groups: [{image.sudo_group}]\n"
        f"    lock_passwd: true\n"
        f"    ssh_authorized_keys:\n"
        f"      - {ssh_pub_key}\n"
        f"\n"
        f"package_update: true\n"
        f"package_upgrade: false\n"
        f"packages:\n"
        f"{packages}\n"
        f"{write_files_block}"
        f"runcmd:\n"
        f"{runcmd}\n"
    )


def _launch_vm(ssh_pub_key: str) -> None:
    """Create a fresh VM disk, cloud-init ISO, launch QEMU, and wait for SSH.

    Assumes VM_DIR, the base cloud image, and the SSH key pair already exist.
    Networking (bridge, TAP, NAT) must already be configured.
    """

    image, vm_disk = _create_vm_disk()

    # cloud-init configuration
    log("Generating cloud-init configuration...")
    mac_address = qemu_mac_address()

    user_data = VM_DIR / "user-data"
    user_data.write_text(_cloud_init_user_data(image, ssh_pub_key))

    meta_data = VM_DIR / "meta-data"
    # Use a unique instance-id so cloud-init treats this as a new instance
    # even when reusing the same VM_DIR.
    instance_id = f"{VM_NAME}-{secrets.token_hex(4)}"
    meta_data.write_text(textwrap.dedent(f"""\
        instance-id: {instance_id}
        local-hostname: {VM_NAME}
    """))

    network_config = VM_DIR / "network-config"
    network_config.write_text(textwrap.dedent(f"""\
        version: 2
        ethernets:
          {image.network_interface}:
            addresses:
              - {VM_IP}/24
            routes:
              - to: 0.0.0.0/0
                via: {VM_GATEWAY}
            nameservers:
              addresses:
                - 8.8.8.8
                - 8.8.4.4
    """))

    # Build cloud-init seed ISO
    seed_iso = VM_DIR / f"{VM_NAME}-seed.iso"
    log(f"Creating cloud-init seed ISO: {seed_iso}")
    run(["genisoimage", "-output", str(seed_iso), "-volid", "cidata",
         "-joliet", "-rock",
         str(user_data), str(meta_data), str(network_config)])

    _boot_vm(vm_disk, mac_address, {"Memory": f"{VM_MEMORY} MB", "CPUs": VM_CPUS, "Bridge": BRIDGE_NAME},
             extra_drives=["-drive", f"file={seed_iso},format=raw,if=virtio"])


def _create_vm_disk() -> tuple[HostImage, Path]:
    """Create the overlay the VM boots from, never smaller than its backing file:
    Azure Container Linux's root partition runs to the end of a 31.4 GiB disk,
    and the guest cannot find a truncated one. qcow2 is sparse."""
    image = resolved_host_image()
    image_file = VM_DIR / image.file_name
    if not image_file.exists():
        die(f"Base image not found: {image_file}. Run create-vm first.")

    vm_disk = VM_DIR / f"{VM_NAME}.qcow2"
    info = json.loads(capture([
        "qemu-img", "info", "-f", image.backing_format,
        "--output=json", str(image_file),
    ]))
    backing_size = int(info["virtual-size"])

    size = max(_parse_size(VM_DISK_SIZE), backing_size)
    if size > _parse_size(VM_DISK_SIZE):
        log(f"Growing overlay to the backing image's {size} bytes")

    log(f"Creating snapshot disk: {vm_disk}")
    run(["qemu-img", "create", "-f", "qcow2", "-b", str(image_file),
         "-F", image.backing_format, str(vm_disk), str(size)])

    return image, vm_disk


def _parse_size(text: str) -> int:
    """Parse a qemu-img size such as "20G" into bytes."""
    units = {"K": 1 << 10, "M": 1 << 20, "G": 1 << 30, "T": 1 << 40}
    trimmed = text.strip().upper()
    if trimmed and trimmed[-1] in units:
        return int(float(trimmed[:-1]) * units[trimmed[-1]])

    return int(trimmed)


def _boot_vm(
    vm_disk: Path,
    mac_address: str,
    details: dict[str, Any],
    extra_drives: list[str] | None = None,
    boot_args: list[str] | None = None,
) -> None:
    """Start QEMU in the background and wait for SSH.

    boot_args carries the firmware selection for images that need one. The
    cloud-init hosts boot with the default SeaBIOS; an image whose boot chain is
    a UKI loaded by shim and systemd-boot needs OVMF and a writable copy of its
    variables store.
    """
    pid_file = VM_DIR / f"{VM_NAME}.pid"
    qemu_log = VM_DIR / f"{VM_NAME}.log"
    log("============================================")
    for name, value in {"Launching VM": VM_NAME, "Host OS": HOST_BASE_OS, **details, "Disk": vm_disk,
                        "IP": VM_IP, "MAC": mac_address, "Log": qemu_log}.items():
        log(f"  {name + ':':<13} {value}")
    log("============================================")

    qemu_args = [
        "qemu-system-x86_64",
        "-cpu", "host", "-accel", "kvm",
        "-m", VM_MEMORY, "-smp", VM_CPUS,
        *(boot_args or []),
        "-drive", f"file={vm_disk},format=qcow2,if=virtio",
        *(extra_drives or []),
        "-netdev", f"tap,id=net0,ifname={TAP_NAME},script=no,downscript=no",
        "-device", f"virtio-net-pci,netdev=net0,mac={mac_address}",
        "-daemonize", "-pidfile", str(pid_file),
        "-serial", f"file:{qemu_log}",
        "-display", "none",
    ]
    run(qemu_args)

    qemu_pid = pid_file.read_text().strip()
    log(f"VM started in background (PID: {qemu_pid})")
    log(f"Waiting for SSH to become available on {VM_IP}...")
    max_attempts = 120
    for attempt in range(1, max_attempts + 1):
        # Check QEMU is still alive
        try:
            os.kill(int(qemu_pid), 0)
        except OSError:
            die(f"QEMU process exited unexpectedly. Check log: {qemu_log}")

        ret = subprocess.run(
            ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=2",
             *SSH_OPTS, SSH_TARGET, "true"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        if ret.returncode == 0:
            break
        if attempt % 10 == 0:
            print(".", end="", flush=True)
        time.sleep(3)
    else:
        die(f"SSH did not become available after {max_attempts} attempts. Check log: {qemu_log}")

    print(flush=True)
    log(f"VM is ready at {VM_IP}")


# ---------------------------------------------------------------------------
# Ignition provisioning
#
# An Ignition host is configured before it boots, with a config that carries
# the bootstrap token and the API server address, so run-agent launches it.
# ---------------------------------------------------------------------------
IGNITION_BOOTSTRAP_UNIT = "unbounded-agent-bootstrap.service"
IGNITION_NETWORK_UNIT = "10-e2e-static.network"
IGNITION_CONFIG_NAME = "config.ign"
# The name the initramfs gives the virtio NIC. Observed on this image; the
# real root uses predictable names, which is why that side matches on MAC.
IGNITION_INITRAMFS_INTERFACE = "eth0"


def ignition_data_url(content: str) -> str:
    return "data:;base64," + base64.b64encode(content.encode()).decode()


def _decode_ignition_source(source: str) -> str | None:
    """Return the content of a base64 data URL, as kubectl-unbounded emits, or
    None for a remote source."""
    if not source.startswith("data:"):
        return None
    return base64.b64decode(source.partition(",")[2]).decode()


def patch_ignition_agent_config(doc: dict, mutate: Callable[[dict], None]) -> None:
    """Rewrite the agent config in a rendered Ignition config, where it is a
    data URL that a text substitution over the document would not reach."""
    for item in doc["storage"]["files"]:
        if item["path"] == "/etc/unbounded/agent/config.json":
            agent_config = json.loads(_decode_ignition_source(item["contents"]["source"]))
            mutate(agent_config)
            item["contents"]["source"] = ignition_data_url(json.dumps(agent_config, indent=2))


def static_network_unit(mac_address: str) -> str:
    """Return the systemd-networkd unit that gives the VM its static address.

    Matched on MAC alone. Every condition in [Match] has to hold, and the
    interface name depends on the machine type, so naming it as well would make
    the unit silently not apply and leave the VM on DHCP.
    """
    return textwrap.dedent(f"""\
        [Match]
        MACAddress={mac_address}

        [Network]
        Address={VM_IP}/24
        Gateway={VM_GATEWAY}
        DNS=8.8.8.8
        DNS=8.8.4.4
    """)


def initramfs_ip_karg() -> str:
    """Return the dracut ip= argument Ignition needs to fetch from the harness.

    The interface has to be named. With the device field empty, bootengine
    writes Name=*, which matches loopback first, so every fetch fails with
    connection refused without a packet reaching the wire.
    """
    return (f"ip={VM_IP}::{VM_GATEWAY}:24:{VM_NAME}:"
            f"{IGNITION_INITRAMFS_INTERFACE}:none:8.8.8.8:8.8.4.4")


# On the Azure platform the initramfs fetches the hostname from Azure's
# metadata endpoint on the first boot, and retries it with no limit; under QEMU
# nothing answers. The generic build of the image masks it already, the Azure
# build does not. The harness writes /etc/hostname through Ignition instead.
IGNITION_METADATA_HOSTNAME_MASK = "rd.systemd.mask=flatcar-metadata-hostname.service"


def ignition_first_boot_kargs(config_url: str) -> str:
    """Return what the harness adds to the first boot's command line: where
    Ignition fetches its config, the initramfs address it fetches it over, and
    the metadata hostname mask. None of it is needed on a later boot."""
    return f"ignition.config.url={config_url} {initramfs_ip_karg()} {IGNITION_METADATA_HOSTNAME_MASK}"


def add_ignition_harness_access(doc: dict, ssh_pub_key: str, mac_address: str) -> dict:
    """Add what the harness needs to drive the VM, and keep the image's own intent.

    As Ignition's user config this displaces the image's OEM config rather than
    merging into it, so what the image expected has to be restated: the Azure
    agent stays masked. The login is specified in full, because a bare name
    leaves the account with its /sbin/nologin shell.
    """
    doc.setdefault("passwd", {}).setdefault("users", []).append({
        "name": VM_SSH_USER,
        "shell": "/bin/bash",
        "groups": ["sudo", "systemd-journal"],
        "sshAuthorizedKeys": [ssh_pub_key],
    })
    doc.setdefault("systemd", {}).setdefault("units", []).append(
        {"name": "waagent.service", "enabled": False, "mask": True})

    files = doc.setdefault("storage", {}).setdefault("files", [])

    # The node registers under the host's hostname, and this image leaves it as
    # "localhost": the metadata hostname service is masked, by the generic
    # build or by ignition_first_boot_kargs, and there is no cloud-init to
    # apply NoCloud's local-hostname. The cloud-init hosts get VM_NAME, so set
    # the same thing here or the node joins under the wrong name.
    files.append({
        "path": "/etc/hostname",
        "mode": 0o644,
        "overwrite": True,
        "contents": {"source": ignition_data_url(f"{VM_NAME}\n")},
    })
    # The ip= karg only configures the initramfs. The real root gets its address
    # from this unit, which outranks the DHCP default the image ships.
    files.append({
        "path": f"/etc/systemd/network/{IGNITION_NETWORK_UNIT}",
        "mode": 0o644,
        "overwrite": True,
        "contents": {"source": ignition_data_url(static_network_unit(mac_address))},
    })

    return doc


def ovmf_firmware() -> tuple[Path, Path]:
    """Locate the OVMF code and variables images.

    The non-Secure-Boot build is used deliberately. shim is happy without it,
    and enabling it would mean enrolling keys for an image the harness patches.
    """
    for code, template in (
        (Path("/usr/share/OVMF/OVMF_CODE.fd"), Path("/usr/share/OVMF/OVMF_VARS.fd")),
        (Path("/usr/share/OVMF/OVMF_CODE_4M.fd"), Path("/usr/share/OVMF/OVMF_VARS_4M.fd")),
        (Path("/usr/share/edk2/ovmf/OVMF_CODE.fd"), Path("/usr/share/edk2/ovmf/OVMF_VARS.fd")),
        (Path("/usr/share/qemu/ovmf-x86_64-code.bin"), Path("/usr/share/qemu/ovmf-x86_64-vars.bin")),
    ):
        if code.is_file() and template.is_file():
            return code, template

    die("OVMF firmware not found. Install the 'ovmf' (or 'edk2-ovmf') package; "
        "an Ignition host boots through its own UEFI bootloader.")
    raise AssertionError("unreachable")


def launch_ignition_vm(ignition_json: str) -> None:
    """Boot the VM through its own bootloader with an Ignition config in place.
    The config source and the initramfs address go on the first boot's command
    line through the patched first-boot addon; see ukiboot for why the boot
    chain is left intact.
    """
    _, vm_disk = _create_vm_disk()

    # It carries the bootstrap token, so it is never readable by others, not
    # even between being written and having its mode set.
    config_path = VM_DIR / IGNITION_CONFIG_NAME
    config_path.unlink(missing_ok=True)
    with os.fdopen(os.open(config_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as config_file:
        config_file.write(ignition_json)
    serve_base = os.environ.get("IGNITION_SERVE_BASE", f"http://{VM_GATEWAY}:{SERVE_PORT}")
    config_url = f"{serve_base}/{IGNITION_CONFIG_NAME}"

    log(f"Patching the ESP first-boot command line in {vm_disk}...")
    patched = ukiboot.patch_firstboot_cmdline(vm_disk, ignition_first_boot_kargs(config_url))
    log(f"Patched {patched.addon} ({patched.used}/{patched.capacity} bytes)")

    code, vars_template = ovmf_firmware()
    vars_file = VM_DIR / f"{VM_NAME}-OVMF_VARS.fd"
    shutil.copyfile(vars_template, vars_file)

    _boot_vm(vm_disk, qemu_mac_address(), {"Config": config_url}, boot_args=[
        "-machine", "q35",
        "-drive", f"if=pflash,format=raw,readonly=on,file={code}",
        "-drive", f"if=pflash,format=raw,file={vars_file}",
    ])


# ---------------------------------------------------------------------------
# create-vm
# ---------------------------------------------------------------------------
def _check_vm_prereqs() -> None:
    # Pre-flight
    required = ["qemu-system-x86_64", "qemu-img"]

    if host_image().provisioning == "ignition":
        # The boot command line is patched through NBD rather than a loop
        # mount, which is what keeps that step unprivileged.
        required.append("qemu-nbd")
        ovmf_firmware()
    else:
        required.append("genisoimage")

    for cmd in required:
        if shutil.which(cmd) is None:
            die(f"{cmd} is required but not found in PATH")
    if not os.access("/dev/kvm", os.R_OK):
        die("/dev/kvm is not accessible. Enable KVM for hardware acceleration.")


def _ensure_vm_ssh_key() -> str:
    VM_DIR.mkdir(parents=True, exist_ok=True)
    SSH_KEY_DIR.mkdir(parents=True, exist_ok=True)

    # Generate SSH key pair
    if not SSH_KEY.exists():
        log("Generating SSH key pair...")
        run(["ssh-keygen", "-t", "ed25519", "-f", str(SSH_KEY), "-N", "", "-q"])

    return SSH_KEY.with_suffix(".pub").read_text().strip()


def create_vm_bridge() -> None:
    """Create bridge networking shared by e2e VMs."""
    log(f"Creating bridge network {BRIDGE_NAME}...")
    run_quiet(["sudo", "ip", "link", "del", BRIDGE_NAME], check=False)
    run(["sudo", "ip", "link", "add", BRIDGE_NAME, "type", "bridge"])
    run(["sudo", "ip", "addr", "add", f"{VM_GATEWAY}/24", "dev", BRIDGE_NAME])
    run(["sudo", "ip", "link", "set", BRIDGE_NAME, "up"])

    # NAT for the VM subnet
    run(["sudo", "iptables", "-t", "nat", "-A", "POSTROUTING",
         "-s", f"{VM_SUBNET}.0/24", "!", "-d", f"{VM_SUBNET}.0/24", "-j", "MASQUERADE"])

    # TAP device
    run(["sudo", "ip", "tuntap", "add", "dev", TAP_NAME, "mode", "tap", "user", str(os.getuid())])
    run(["sudo", "ip", "link", "set", TAP_NAME, "master", BRIDGE_NAME])
    run(["sudo", "ip", "link", "set", TAP_NAME, "up"])

    # Prevent NetworkManager from detaching interfaces from the bridge.
    _nm_unmanage(BRIDGE_NAME)


def launch_vm() -> None:
    """Launch a QEMU VM on an existing e2e bridge."""
    _check_vm_prereqs()
    ssh_pub_key = _ensure_vm_ssh_key()

    # TAP device
    run_quiet(["sudo", "ip", "link", "delete", TAP_NAME], check=False)
    run(["sudo", "ip", "tuntap", "add", "dev", TAP_NAME, "mode", "tap", "user", str(os.getuid())])
    run(["sudo", "ip", "link", "set", TAP_NAME, "master", BRIDGE_NAME])
    run(["sudo", "ip", "link", "set", TAP_NAME, "up"])
    _nm_unmanage(TAP_NAME)

    image = resolved_host_image()
    acquire_host_image(image)

    # An Ignition host's config needs the bootstrap token; run-agent launches it.
    if image.provisioning == "ignition":
        log("Ignition host: VM launch deferred to run-agent")
        return

    _launch_vm(ssh_pub_key)


def acquire_host_image(image: HostImage) -> Path:
    """Place the base image in VM_DIR, verified, and return its path. A file://
    source is linked rather than copied; the VM boots from an overlay."""
    image_file = VM_DIR / image.file_name

    if image.url.startswith("file://"):
        source = Path(image.url[len("file://"):])
        if not image_file.exists():
            image_file.symlink_to(source)
        log(f"Using local image: {source}")
        if image.sha256:
            verify_sha256(image_file, image.sha256)
    elif image_file.exists() and (not image.sha256 or file_sha256(image_file) == image.sha256.lower()):
        # Checked again rather than trusted: a build republished under the same
        # id would otherwise keep booting the earlier image.
        log(f"Using existing image: {image_file}")
    else:
        if image_file.exists():
            log(f"{image_file} does not match its published sha256; replacing it")
            image_file.unlink()
        # Made under another name and renamed only once verified, so an
        # interrupted download never sits under the name that is trusted.
        partial = image_file.with_name(image_file.name + ".part")
        partial.unlink(missing_ok=True)
        if image.gallery:
            export_gallery_image(image.gallery, partial)
        else:
            log(f"Downloading {HOST_BASE_OS} host image...")
            download_file(image.url, partial, auth=image.auth)
            if image.sha256:
                verify_sha256(partial, image.sha256)
        partial.replace(image_file)

    run(["qemu-img", "info", "-f", image.backing_format, str(image_file)])

    return image_file


# The gallery export's temporary disks carry this tag, and only disks with it
# are ever swept.
ACL_EXPORT_DISK_TAG = "unbounded-acl-e2e"
# A disk older than this was left by a job that is gone: a canceled job does
# not run its cleanup. It is far longer than any job, so a running export is
# never touched.
ACL_EXPORT_STALE_AFTER = 6 * 3600
# The download takes seconds in CI and under a minute locally, and the SAS is
# revoked as soon as it ends; this only bounds a SAS that outlives a dead job.
ACL_EXPORT_SAS_SECONDS = 600
ACL_EXPORT_CHUNK = 8 << 20
ACL_EXPORT_WORKERS = 16
VHD_FOOTER_SIZE = 512


def export_gallery_image(version_id: str, destination: Path) -> None:
    """Write a shared gallery image version to destination as qcow2.

    A gallery image cannot be downloaded as such. It is copied to a temporary
    managed disk in ACL_IMAGE_RESOURCE_GROUP and read through a read-only SAS,
    and the disk is deleted whether or not that worked. Only the pages the disk
    has written are fetched, about 850 MiB of a 32.5 GiB disk, into a sparse
    fixed VHD, which is the raw disk followed by a footer.

    The footer is cut off and the raw disk converted, rather than the VHD.
    qemu-img before 10.0 sizes a VHD Azure wrote from its CHS geometry, not
    its footer's size, and loses 640 KiB off the end of this one, and with it
    the GPT's backup header; the guest then finds no partitions at all. Ubuntu
    24.04 ships 8.2. The qcow2 has to come out at the disk's exact size,
    whatever qemu-img the host has.

    The gallery publishes no digest to check the result against. The transfer
    is TLS from Azure, the VHD footer and the qcow2 are checked, and the
    qcow2's sha256 is logged.
    """
    if not ACL_IMAGE_RESOURCE_GROUP:
        die("ACL_IMAGE_RESOURCE_GROUP must name the resource group, in "
            f"{ACL_IMAGE_GALLERY_LOCATION}, where the gallery image is exported")

    sweep_stale_export_disks()

    run_label = os.environ.get("GITHUB_RUN_ID", "local")
    disk = f"{ACL_EXPORT_DISK_TAG}-{run_label}-{secrets.token_hex(3)}"
    vhd = destination.with_name(destination.name + ".vhd")
    started = time.monotonic()
    log(f"Exporting {version_id} through disk {disk} in {ACL_IMAGE_RESOURCE_GROUP}...")

    try:
        try:
            acl_az(["disk", "create", "-g", ACL_IMAGE_RESOURCE_GROUP, "-n", disk,
                    "--location", ACL_IMAGE_GALLERY_LOCATION, "--sku", "Standard_LRS",
                    "--gallery-image-reference", version_id,
                    "--tags", f"purpose={ACL_EXPORT_DISK_TAG}", f"run={run_label}",
                    "--query", "id", "-o", "tsv"])
            try:
                download_page_blob(_grant_export_sas(disk), vhd)
            finally:
                # Azure does not delete a disk while a SAS on it is active.
                _acl_az_best_effort(["disk", "revoke-access", "-g", ACL_IMAGE_RESOURCE_GROUP, "-n", disk],
                                    f"revoke access to disk {disk}")
        finally:
            _acl_az_best_effort(["disk", "delete", "-g", ACL_IMAGE_RESOURCE_GROUP, "-n", disk, "--yes"],
                                f"delete disk {disk}")

        log("Converting the exported disk to qcow2...")
        disk_bytes = vhd.stat().st_size - VHD_FOOTER_SIZE
        os.truncate(vhd, disk_bytes)
        run(["qemu-img", "convert", "-f", "raw", "-O", "qcow2", str(vhd), str(destination)])
        run(["qemu-img", "check", "-f", "qcow2", str(destination)])
        info = json.loads(capture(["qemu-img", "info", "-f", "qcow2", "--output=json", str(destination)]))
        if info.get("virtual-size") != disk_bytes:
            raise RuntimeError(f"the qcow2 is {info.get('virtual-size')} bytes, the disk {disk_bytes}")
    except (RuntimeError, subprocess.CalledProcessError) as exc:
        destination.unlink(missing_ok=True)
        die(f"exporting {version_id} failed: {exc}")
    except BaseException:
        destination.unlink(missing_ok=True)
        raise
    finally:
        vhd.unlink(missing_ok=True)

    log(f"Exported {version_id} in {time.monotonic() - started:.0f}s: {destination.stat().st_size} bytes, "
        f"sha256 {file_sha256(destination)}")


def _grant_export_sas(disk: str) -> str:
    """Return a read SAS on the disk. It goes nowhere but this process's own
    requests, and is masked in GitHub's log in case anything prints it."""
    granted = json.loads(acl_az([
        "disk", "grant-access", "-g", ACL_IMAGE_RESOURCE_GROUP, "-n", disk,
        "--access-level", "Read", "--duration-in-seconds", str(ACL_EXPORT_SAS_SECONDS), "-o", "json",
    ]))
    sas = granted.get("accessSas") or granted.get("accessSAS") or ""
    if not sas.startswith("https://"):
        die(f"grant-access on disk {disk} returned no SAS")
    if os.environ.get("GITHUB_ACTIONS") == "true":
        for secret in sas_secrets(sas):
            print(f"::add-mask::{secret}", flush=True)

    return sas


def sas_secrets(sas: str) -> list[str]:
    """Return what to mask for a SAS: the whole URL, and its signature on its
    own, both as the URL carries it, percent-encoded, and decoded. Either form
    of the signature is all an error that prints part of the URL, or the URL
    decoded, would need to leak; GitHub masks only exact matches."""
    query = urllib.parse.urlsplit(sas).query
    encoded = [value for key, _, value in (part.partition("=") for part in query.split("&")) if key == "sig"]
    decoded = urllib.parse.parse_qs(query).get("sig", [])

    return list(dict.fromkeys(secret for secret in [sas, *encoded, *decoded] if secret))


def _acl_az_best_effort(args: list[str], what: str) -> str | None:
    """Run az for cleanup, which must not fail the run: whatever it leaves, the
    next export's sweep removes."""
    try:
        return capture(_acl_az_command(args))
    except subprocess.CalledProcessError as exc:
        # Through warn(), which escapes it: az's stderr is not ours, and a line
        # break in it would otherwise start a workflow command.
        warn(f"could not {what}: {(exc.stderr or '').strip()[-500:]}")
        return None


def sweep_stale_export_disks(now: float | None = None) -> None:
    """Delete export disks that jobs which are gone left behind."""
    listed = _acl_az_best_effort([
        "disk", "list", "-g", ACL_IMAGE_RESOURCE_GROUP,
        "--query", f"[?tags.purpose=='{ACL_EXPORT_DISK_TAG}'].{{name:name,created:timeCreated,state:diskState}}",
        "-o", "json",
    ], "list earlier export disks")
    if listed is None:
        return

    cutoff = (time.time() if now is None else now) - ACL_EXPORT_STALE_AFTER
    for disk in json.loads(listed or "[]"):
        # A disk whose age is unknown is left alone: it could be a running
        # export's. The sweep is cleanup, and must not fail the export.
        try:
            created = _azure_timestamp(disk["created"])
        except (KeyError, TypeError, ValueError):
            warn(f"not sweeping export disk {disk.get('name')!r}: its creation time {disk.get('created')!r} "
                 "cannot be read")
            continue
        if created > cutoff:
            continue
        log(f"Deleting export disk {disk['name']}, created {disk['created']} by an earlier job")
        if disk.get("state") == "ActiveSAS":
            _acl_az_best_effort(["disk", "revoke-access", "-g", ACL_IMAGE_RESOURCE_GROUP, "-n", disk["name"]],
                                f"revoke access to disk {disk['name']}")
        _acl_az_best_effort(["disk", "delete", "-g", ACL_IMAGE_RESOURCE_GROUP, "-n", disk["name"], "--yes"],
                            f"delete disk {disk['name']}")


def _azure_timestamp(text: str) -> float:
    """Parse an ARM timestamp, which can carry seven fractional digits."""
    text = re.sub(r"(\.\d{6})\d+", r"\1", text).replace("Z", "+00:00")
    return datetime.datetime.fromisoformat(text).timestamp()


BlobFetch = Callable[[str, dict[str, str]], tuple[bytes, dict[str, str]]]


def download_page_blob(sas: str, destination: Path, fetch: BlobFetch | None = None) -> None:
    """Download the written pages of a page blob, such as a managed disk read
    through its SAS, into a sparse file of the blob's size.

    The SAS never leaves this process: it is on no command line, and no error
    raised here names it.
    """
    fetch = fetch or _blob_request
    ranges: list[tuple[int, int]] = []
    marker = ""
    size = 0
    while True:
        query = "&comp=pagelist" + (f"&marker={urllib.parse.quote(marker)}" if marker else "")
        body, headers = fetch(sas + query, {})
        size = int(headers.get("x-ms-blob-content-length", "0"))
        root = ElementTree.fromstring(body)
        ranges += [(int(r.findtext("Start") or 0), int(r.findtext("End") or 0)) for r in root.findall("PageRange")]
        marker = root.findtext("NextMarker") or ""
        if not marker:
            break

    if size < VHD_FOOTER_SIZE:
        raise RuntimeError(f"the exported disk reports a size of {size} bytes")
    chunks = page_chunks(ranges)
    total = sum(stop - start + 1 for start, stop in chunks)
    log(f"Downloading {total >> 20} MiB written in a {size >> 20} MiB disk...")

    started = time.monotonic()
    lock = threading.Lock()
    fetched = [0, 0]
    fd = os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.ftruncate(fd, size)

        def fetch_chunk(chunk: tuple[int, int]) -> None:
            start, stop = chunk
            data, _headers = fetch(sas, {"Range": f"bytes={start}-{stop}"})
            if len(data) != stop - start + 1:
                raise RuntimeError(f"read {len(data)} bytes at offset {start}, expected {stop - start + 1}")
            # The file is sparse, so a zero chunk is already there.
            if data.count(0) != len(data):
                os.pwrite(fd, data, start)
            with lock:
                fetched[0] += len(data)
                step = total // 10 or 1
                if fetched[0] // step != fetched[1]:
                    fetched[1] = fetched[0] // step
                    log(f"  {fetched[0] >> 20} of {total >> 20} MiB")

        with concurrent.futures.ThreadPoolExecutor(ACL_EXPORT_WORKERS) as pool:
            futures = [pool.submit(fetch_chunk, chunk) for chunk in chunks]
            try:
                for future in concurrent.futures.as_completed(futures):
                    future.result()
            except BaseException:
                for future in futures:
                    future.cancel()
                raise
        os.fsync(fd)
    finally:
        os.close(fd)

    elapsed = time.monotonic() - started
    log(f"Downloaded {total >> 20} MiB in {elapsed:.0f}s ({total / max(elapsed, 0.001) / (1 << 20):.0f} MiB/s)")
    check_fixed_vhd(destination, size)


def page_chunks(ranges: list[tuple[int, int]], chunk: int = ACL_EXPORT_CHUNK) -> list[tuple[int, int]]:
    """Split inclusive page ranges into inclusive ranges of at most chunk bytes."""
    out = []
    for start, end in ranges:
        while start <= end:
            stop = min(end, start + chunk - 1)
            out.append((start, stop))
            start = stop + 1
    return out


def check_fixed_vhd(path: Path, size: int) -> None:
    """Fail unless path ends in the footer of a fixed VHD of its size, which is
    what a managed disk is and what qemu-img's vpc driver reads."""
    with path.open("rb") as handle:
        handle.seek(size - VHD_FOOTER_SIZE)
        footer = handle.read(VHD_FOOTER_SIZE)
    cookie, current, kind = footer[:8], int.from_bytes(footer[48:56], "big"), int.from_bytes(footer[60:64], "big")
    if cookie != b"conectix" or kind != 2 or current != size - VHD_FOOTER_SIZE:
        raise RuntimeError(f"the exported disk is not a fixed VHD of {size} bytes "
                           f"(cookie {cookie!r}, type {kind}, size {current})")


def _blob_request(url: str, headers: dict[str, str]) -> tuple[bytes, dict[str, str]]:
    """GET from blob storage, retrying what may pass. Errors name the status or
    the failure, never the URL, which carries the SAS."""
    request = urllib.request.Request(url, headers={"x-ms-version": "2021-12-02", **headers})
    attempts = 5
    for attempt in range(1, attempts + 1):
        try:
            with urllib.request.urlopen(request, timeout=120) as response:
                return response.read(), {k.lower(): v for k, v in response.headers.items()}
        except urllib.error.HTTPError as exc:
            if (exc.code < 500 and exc.code != 429) or attempt == attempts:
                raise RuntimeError(f"blob storage answered HTTP {exc.code} {exc.reason}") from None
        except (urllib.error.URLError, http.client.HTTPException, OSError) as exc:
            if attempt == attempts:
                raise RuntimeError(f"blob storage request failed: {type(exc).__name__}") from None
        time.sleep(2 * attempt)

    raise AssertionError("unreachable")


def create_vm() -> None:
    """Create bridge networking and launch a QEMU VM."""
    _check_vm_prereqs()
    create_vm_bridge()
    launch_vm()


# ---------------------------------------------------------------------------
# external network block
# ---------------------------------------------------------------------------
def _container_ips(container: str) -> list[str]:
    """Return Docker/Podman network IPs for *container*."""
    if shutil.which(CONTAINER_ENGINE) is None:
        return []

    result = subprocess.run(
        [CONTAINER_ENGINE, "inspect", "-f", "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}", container],
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        return []

    return [ip for ip in result.stdout.split() if ip]


def _kind_control_plane_ips() -> list[str]:
    """Return known control plane IPs that blocked-network VMs may reach."""
    ips = {f"{VM_SUBNET}.2"}

    if shutil.which(KUBECTL) is not None:
        result = subprocess.run(
            [KUBECTL, "get", "node", KIND_CONTAINER, "-o", "jsonpath={.status.addresses[?(@.type=='InternalIP')].address}"],
            capture_output=True,
            text=True,
        )
        if result.returncode == 0:
            ips.update(ip for ip in result.stdout.split() if ip)

    ips.update(_container_ips(KIND_CONTAINER))

    return sorted(ips)


def _local_registry_ips() -> list[str]:
    """Return local registry container IPs that blocked-network VMs may reach."""
    return _container_ips(LOCAL_ARTIFACT_REGISTRY_NAME)


def _external_network_block_rules(vm_ip: str = VM_IP) -> list[list[str]]:
    """Return iptables FORWARD rules that block VM egress outside e2e networks."""
    rules = [["-s", vm_ip, "-d", f"{VM_SUBNET}.0/24", "-j", "ACCEPT"]]

    for ip in _kind_control_plane_ips() + _local_registry_ips():
        rules.append(["-s", vm_ip, "-d", ip, "-j", "ACCEPT"])

    rules.extend([
        ["-s", vm_ip, "-d", "10.244.0.0/16", "-j", "ACCEPT"],
        ["-s", vm_ip, "-d", "10.96.0.0/12", "-j", "ACCEPT"],
        ["-s", vm_ip, "-j", "REJECT"],
    ])

    return rules


def unblock_external_network(vm_ip: str = VM_IP) -> None:
    """Remove VM external egress block rules."""
    if shutil.which("iptables") is None:
        return

    for rule in _external_network_block_rules(vm_ip):
        for _ in range(10):
            result = run_quiet(["sudo", "iptables", "-D", "FORWARD", *rule], check=False)
            if result.returncode != 0:
                break


def unblock_all_external_network_rules() -> None:
    """Remove external egress block rules for default and config e2e VMs."""
    unblock_external_network(VM_IP)
    if not (VM_DIR / "node-config-scenarios").exists():
        return

    for index, _cfg in enumerate(discover_node_configs()):
        unblock_external_network(f"{VM_SUBNET}.{10 + index}")


def block_external_network() -> None:
    """Block VM egress outside local e2e networks while keeping cluster access."""
    log(f"Blocking external network egress from VM {VM_IP}...")
    if shutil.which("iptables") is None:
        die("iptables is required but not found in PATH")

    unblock_external_network(VM_IP)
    for rule in reversed(_external_network_block_rules(VM_IP)):
        run(["sudo", "iptables", "-I", "FORWARD", "1", *rule])


def prepare_blocked_network_vm() -> None:
    """Install host packages that are outside the bootstrap artifact bundle."""
    log("Preparing VM host packages before blocking external egress...")
    wait_for_cloud_init()
    ssh_cmd(r"""
sudo bash -s <<'SH'
set -euo pipefail
if command -v apt-get >/dev/null 2>&1; then
    export DEBIAN_FRONTEND=noninteractive
    rm -f /var/cache/apt/pkgcache.bin /var/cache/apt/srcpkgcache.bin
    apt-get update
    apt-get install -y systemd-container curl nftables util-linux
elif command -v tdnf >/dev/null 2>&1; then
    tdnf install -y systemd-container curl nftables util-linux
elif command -v dnf >/dev/null 2>&1; then
    dnf install -y systemd-container curl nftables util-linux
elif command -v yum >/dev/null 2>&1; then
    yum install -y systemd-container curl nftables util-linux
else
    echo "no supported package manager found for blocked-network preparation" >&2
    exit 1
fi
SH
""")


# ---------------------------------------------------------------------------
# ensure-kind-bridge
# ---------------------------------------------------------------------------
VETH_HOST = "veth-kind-e2e"
VETH_KIND = "eth-e2e"


def ensure_kind_bridge() -> None:
    """Ensure the Kind container is connected to the VM bridge via a veth pair.

    Checks whether veth-kind-e2e is attached to virbr-e2e on the host and
    eth-e2e exists inside the Kind container with the correct IP.  If
    anything is missing or broken the veth pair is (re)created.

    This is safe to call repeatedly (idempotent) and is used between
    Case 1 and Case 2 to guard against the veth pair being detached from
    the bridge by external events (Docker, kernel, etc.).
    """
    log(f"Ensuring Kind container is attached to bridge {BRIDGE_NAME}...")

    needs_repair = False

    # 1. Check if veth-kind-e2e exists on the host and is a member of
    #    the correct bridge.
    result = subprocess.run(
        ["ip", "-j", "link", "show", VETH_HOST],
        capture_output=True, text=True,
    )
    if result.returncode != 0:
        log(f"  {VETH_HOST} does not exist on host - will create")
        needs_repair = True
    else:
        try:
            link_info = json.loads(result.stdout)
            master = link_info[0].get("master", "")
            if master != BRIDGE_NAME:
                log(f"  {VETH_HOST} exists but master='{master}' (expected '{BRIDGE_NAME}') - will recreate")
                needs_repair = True
            else:
                log(f"  {VETH_HOST} is correctly attached to {BRIDGE_NAME}")
        except (ValueError, IndexError, KeyError):
            log(f"  Could not parse ip -j output for {VETH_HOST} - will recreate")
            needs_repair = True

    # 2. Check if eth-e2e exists inside the Kind container with the
    #    expected IP address.
    if not needs_repair:
        result = subprocess.run(
            ["docker", "exec", KIND_CONTAINER, "ip", "addr", "show", VETH_KIND],
            capture_output=True, text=True,
        )
        if result.returncode != 0:
            log(f"  {VETH_KIND} does not exist in Kind container - will recreate")
            needs_repair = True
        elif f"{VM_SUBNET}.2/24" not in result.stdout:
            log(f"  {VETH_KIND} exists but missing {VM_SUBNET}.2/24 - will recreate")
            needs_repair = True

    if not needs_repair:
        log("  Bridge attachment is healthy - no action needed")
        return

    # 3. Repair: delete any stale veth and recreate the pair.
    log("  Repairing bridge attachment...")
    kind_pid = capture([
        "docker", "inspect", KIND_CONTAINER,
        "--format", "{{.State.Pid}}",
    ])

    # Deleting either end destroys the whole pair, so this is safe even
    # if only one end still exists.
    run_quiet(["sudo", "ip", "link", "delete", VETH_HOST], check=False)

    run(["sudo", "ip", "link", "add", VETH_HOST, "type", "veth",
         "peer", "name", VETH_KIND])
    run(["sudo", "ip", "link", "set", VETH_HOST, "master", BRIDGE_NAME])
    run(["sudo", "ip", "link", "set", VETH_HOST, "up"])
    run(["sudo", "ip", "link", "set", VETH_KIND, "netns", kind_pid])
    run(["sudo", "nsenter", "-t", kind_pid, "-n",
         "ip", "addr", "add", f"{VM_SUBNET}.2/24", "dev", VETH_KIND])
    run(["sudo", "nsenter", "-t", kind_pid, "-n",
         "ip", "link", "set", VETH_KIND, "up"])

    # Prevent NetworkManager from detaching the veth from the bridge.
    _nm_unmanage(VETH_HOST)

    log(f"  Repaired: {VETH_HOST} -> {BRIDGE_NAME} -> {VETH_KIND} in Kind container")


# ---------------------------------------------------------------------------
# configure-kind-node-ip
# ---------------------------------------------------------------------------
# The Kind control-plane container's address on the VM bridge (assigned to
# eth-e2e / VETH_KIND by ensure_kind_bridge). Kept in sync with that setup.
CONTROL_PLANE_BRIDGE_IP = f"{VM_SUBNET}.2"


def configure_kind_node_ip() -> None:
    """Advertise the Kind control-plane Node's VM-bridge IP.

    By default the Kind control-plane Node advertises its Docker-network
    address (for example 172.18.0.2). Kindnet running on a QEMU worker node -
    which is only attached to the VM bridge subnet - then tries to install the
    control-plane pod CIDR route with that Docker address as the
    next hop. The Docker address is not on any interface the worker owns, so
    ``ip route add ... via <docker-ip>`` fails with "network is unreachable",
    kindnet panics ("Maximum retries reconciling node routes"), and the worker
    never receives a CNI config (kubelet stays NetworkPluginNotReady).

    Reconfiguring the control-plane kubelet to advertise the bridge-reachable
    address (CONTROL_PLANE_BRIDGE_IP, assigned to eth-e2e by
    ensure_kind_bridge) makes that next hop on-link for every worker, so route
    reconciliation succeeds and the worker becomes Ready promptly.

    Must run after the Kind container is attached to the VM bridge (so the IP
    is a local address kubelet accepts) and before any worker node joins. It is
    idempotent: re-running replaces any existing --node-ip with the same value.

    The control-plane API TLS cert SANs cover the Docker address, so kindnet's
    CONTROL_PLANE_ENDPOINT (API connection) is left pointing at the Docker IP;
    only the Node's advertised InternalIP - used as a routing next hop, not for
    TLS - is changed here.
    """
    node_ip = CONTROL_PLANE_BRIDGE_IP
    log(f"Configuring {KIND_CONTAINER} kubelet to advertise node IP {node_ip}")

    # Rewrite KUBELET_KUBEADM_ARGS in place: drop any existing --node-ip and
    # append ours, then restart kubelet so the Node re-registers the new IP.
    script = textwrap.dedent(f"""\
        set -eu
        . /var/lib/kubelet/kubeadm-flags.env
        set -- $KUBELET_KUBEADM_ARGS
        new_args=""
        for arg do
          case "$arg" in
            --node-ip=*) ;;
            *) new_args="$new_args $arg" ;;
          esac
        done
        new_args="${{new_args# }}"
        printf 'KUBELET_KUBEADM_ARGS="%s --node-ip={node_ip}"\\n' "$new_args" \\
          >/var/lib/kubelet/kubeadm-flags.env
        systemctl restart kubelet
    """)
    run([CONTAINER_ENGINE, "exec", KIND_CONTAINER, "sh", "-c", script])

    log(f"Waiting for Node '{KIND_CONTAINER}' to advertise InternalIP {node_ip}...")
    for elapsed in range(0, 120, 3):
        result = subprocess.run(
            [KUBECTL, "get", "node", KIND_CONTAINER, "-o",
             "jsonpath={.status.addresses[?(@.type=='InternalIP')].address}"],
            capture_output=True, text=True,
        )
        if result.returncode == 0 and result.stdout.split() == [node_ip]:
            log(f"Node '{KIND_CONTAINER}' advertises InternalIP {node_ip} after {elapsed}s")
            return
        time.sleep(3)

    kubectl(["get", "node", KIND_CONTAINER, "-o", "wide"])
    die(f"Timed out waiting for Node '{KIND_CONTAINER}' to advertise InternalIP {node_ip}")


# ---------------------------------------------------------------------------
# run-agent
# ---------------------------------------------------------------------------
def run_agent(node_config: NodeConfig, *, reinstall: bool = False) -> None:
    """Build agent, generate bootstrap script, and run it on the VM."""

    # The Ignition path serves the agent binary it stages itself. An agent from
    # elsewhere, as the configuration scenarios pass, is never staged or served.
    if os.environ.get("AGENT_URL") and host_image().provisioning == "ignition":
        die("AGENT_URL is not supported with Ignition, so neither is the configuration suite; "
            "run E2E_SUITE=lifecycle")

    if not SSH_KEY.exists():
        die(f"SSH key not found: {SSH_KEY}. Run create-vm first.")
    for cmd in (KUBECTL,):
        if shutil.which(cmd) is None:
            die(f"{cmd} is required but not found in PATH")

    agent_url_override = os.environ.get("AGENT_URL", "")
    if agent_url_override:
        _run_agent_inner(agent_url_override, node_config, reinstall=reinstall)
        log("Agent bootstrap completed")
        return

    agent_url = prepare_agent_artifacts()
    log(f"Starting HTTP file server on {VM_GATEWAY}:{SERVE_PORT}...")
    handler = _make_handler(str(VM_DIR))
    httpd = HTTPServer((VM_GATEWAY, SERVE_PORT), handler)
    server_thread = Thread(target=httpd.serve_forever, daemon=True)
    server_thread.start()
    log(f"Agent download URL: {agent_url}")

    try:
        _run_agent_inner(agent_url, node_config, reinstall=reinstall)
    finally:
        httpd.shutdown()

    log("Agent bootstrap completed")


def inject_late_bootstrap_failure() -> None:
    """Block the same late daemon asset used by the manual recovery suite."""
    inject = (
        "for i in $(seq 1 600); do "
        "if test -f /var/lib/unbounded/agent/install-state.json; then "
        f"mkdir -p {DAEMON_BIN_DIR}/unbounded-agent-daemon-recovery.sh; exit 0; fi; "
        "sleep 1; done; exit 1"
    )
    ssh_cmd("sudo systemd-run --unit=p6-bootstrap-injection --collect /bin/bash -c " + shlex.quote(inject))


def assert_ssh_registration(machine_name: str, hostname: str, machine: dict,
                            nodes: list[dict]) -> str:
    """Require the persisted binding and both readiness signals, not just existence."""
    if not hostname or hostname == machine_name:
        die("SSH registration requires a different, nonempty OS hostname")
    if machine.get("status", {}).get("phase") != "Ready":
        die("SSH-registered Machine is not Ready")
    reference = machine.get("spec", {}).get("kubernetes", {}).get("nodeRef", {}).get("name")
    if reference != machine_name:
        die(f"SSH registration stored unexpected NodeRef: {reference!r}")
    if any(node.get("metadata", {}).get("name") == hostname for node in nodes):
        die("SSH registration created an unexpected hostname-named Node")
    matching = [node for node in nodes if node.get("metadata", {}).get("name") == machine_name]
    if len(matching) != 1:
        die(f"expected exactly one SSH-registered Node named {machine_name}")
    node = matching[0]
    if not any(condition.get("type") == "Ready" and condition.get("status") == "True"
               for condition in node.get("status", {}).get("conditions", [])):
        die("SSH-registered Node is not Kubernetes Ready")
    uid = node.get("metadata", {}).get("uid", "")
    if not uid:
        die("SSH-registered Node has no UID")
    return uid


def assert_ssh_retry(before: dict, after: dict) -> None:
    """An incomplete installation must converge without replacing the running node."""
    if before.get("phase") != "installing" or after.get("phase") != "complete":
        die("SSH retry did not take an incomplete installation to completion")
    for field in ("installID", "pid", "appliedConfig", "nodeUID"):
        if not before.get(field) or before[field] != after.get(field):
            die(f"SSH retry changed or lost {field}")
    if not str(before["pid"]).isdigit() or int(before["pid"]) <= 0:
        die("SSH retry did not preserve a running nspawn process")


def wait_for_ssh_machine_phase(name: str, phase: str, timeout_secs: int = 1200, *,
                               resource_version: str | None = None) -> dict:
    """Replay transient failures from a cursor; poll stable convergence phases."""
    deadline = time.monotonic() + timeout_secs
    if phase != "Failed":
        while time.monotonic() < deadline:
            machine = json.loads(kubectl_capture(["get", "machine", name, "-o", "json",
                                                 "--request-timeout=15s"]))
            if machine.get("status", {}).get("phase") == phase:
                return machine
            time.sleep(5)
        die(f"SSH Machine {name} did not reach {phase} within {timeout_secs}s")
    if not resource_version:
        die("SSH Machine failure watch requires a pre-provisioning resourceVersion")
    decoder = json.JSONDecoder()
    while (remaining := deadline - time.monotonic()) > 0:
        window = min(15, remaining)
        query = urllib.parse.urlencode({
            "watch": "true", "fieldSelector": f"metadata.name={name}",
            "resourceVersion": resource_version, "timeoutSeconds": max(1, int(window)),
        })
        watch_url = f"/apis/unbounded-cloud.io/v1alpha3/machines?{query}"
        result = None
        try:
            result = subprocess.run([KUBECTL, "get", "--raw", watch_url],
                                    capture_output=True, text=True, timeout=window)
            output = result.stdout
        except subprocess.TimeoutExpired as exc:
            output = exc.stdout or ""
        if isinstance(output, bytes):
            output = output.decode("utf-8", errors="replace")
        output = output.lstrip()
        while output:
            try:
                event, end = decoder.raw_decode(output)
            except json.JSONDecodeError:
                # A killed watch can end mid-event; replay it from the last complete cursor.
                break
            output = output[end:].lstrip()
            machine = event.get("object", {})
            if event.get("type") == "ERROR":
                die(f"SSH Machine watch failed: {machine.get('reason')} ({machine.get('code')})")
            resource_version = machine.get("metadata", {}).get("resourceVersion", resource_version)
            if event.get("type") not in ("ADDED", "MODIFIED"):
                continue
            status = machine.get("status", {})
            asset_failed = f"{DAEMON_BIN_DIR}/unbounded-agent-daemon-recovery.sh" in status.get("message", "")
            if status.get("phase") == phase and asset_failed:
                return machine
        if result is not None:
            result.check_returncode()
            time.sleep(min(1, max(0, deadline - time.monotonic())))
    die(f"SSH Machine {name} did not reach {phase} within {timeout_secs}s")


def ssh_registration_snapshot(machine_name: str) -> dict:
    deadline = time.monotonic() + 45
    state = json.loads(bounded_ssh(
        "sudo cat /var/lib/unbounded/agent/install-state.json", deadline, check=True).stdout)
    pid = bounded_ssh(
        "systemctl show systemd-nspawn@kube1.service --property=MainPID --value",
        deadline, check=True).stdout.strip()
    applied = bounded_ssh(
        "sudo sha256sum /etc/unbounded/agent/kube1-applied-config.json",
        deadline, check=True).stdout.split()[0]
    node = json.loads(kubectl_capture(["get", "node", machine_name, "-o", "json"]))
    return {
        "installID": state.get("installID"), "phase": state.get("phase"),
        "pid": pid, "appliedConfig": applied, "nodeUID": node.get("metadata", {}).get("uid"),
    }


def _run_ssh_registration_inner(agent_url: str) -> None:
    machine_name = f"{E2E_SITE_NAME}-{AGENT_MACHINE_NAME}"
    config_name = f"{machine_name}-config"
    wait_for_cloud_init()
    hostname = ssh_capture("test ! -e /var/lib/unbounded/agent/install-state.json && hostname").strip()
    if not hostname or hostname == machine_name:
        die("SSH registration requires a fresh VM with a mismatched hostname")
    # Capture before registration; a Failed status can immediately become Provisioning.
    resource_version = ""
    # A generic kubectl List can omit the collection's watch cursor.
    for resource, args in (
        ("nodes", ["get", "nodes", "-o", "json"]),
        ("machines", ["get", "--raw", "/apis/unbounded-cloud.io/v1alpha3/machines"]),
    ):
        listing = json.loads(kubectl_capture(args))
        existing = listing["items"]
        if any(obj["metadata"]["name"] in (machine_name, hostname) for obj in existing):
            die(f"SSH registration requires fresh {resource}")
        if resource == "machines":
            resource_version = listing["metadata"]["resourceVersion"]

    token_id, token_secret = secrets.token_hex(3), secrets.token_hex(8)
    kubectl(["apply", "-f", "-"], input=json.dumps({
        "apiVersion": "v1", "kind": "Secret",
        "metadata": {"name": f"bootstrap-token-{token_id}", "namespace": "kube-system",
                     "labels": {"unbounded-cloud.io/site": E2E_SITE_NAME}},
        "type": "bootstrap.kubernetes.io/token",
        "stringData": {
            "token-id": token_id, "token-secret": token_secret,
            "expiration": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 86400)),
            "usage-bootstrap-authentication": "true", "usage-bootstrap-signing": "true",
            "auth-extra-groups": "system:bootstrappers:unbounded-agent-daemons",
        },
    }).encode())
    kubectl(["apply", "-f", "-"], input=json.dumps({
        "apiVersion": "unbounded-cloud.io/v1alpha3", "kind": "MachineConfiguration",
        "metadata": {"name": config_name},
        "spec": {"updateStrategy": {"type": "OnDelete"}, "template": {
            "kubernetes": {"version": kubernetes_server_version()},
        }},
    }).encode())

    inject_late_bootstrap_failure()
    run([KUBECTL_UNBOUNDED, "machine", "register",
         "--site", E2E_SITE_NAME, "--name", AGENT_MACHINE_NAME,
         "--host", VM_IP, "--ssh-username", VM_SSH_USER,
         "--ssh-private-key", str(SSH_KEY), "--namespace", UNBOUNDED_NS,
         "--agent-url", agent_url])
    initial = json.loads(kubectl_capture(["get", "machine", machine_name, "-o", "json"]))
    if initial.get("spec", {}).get("kubernetes", {}).get("nodeRef"):
        die("SSH registration unexpectedly started with a NodeRef")
    kubectl(["patch", "machine", machine_name, "--type=merge", "-p", json.dumps({
        "spec": {"configurationRef": {"name": config_name}},
    })])

    failed = wait_for_ssh_machine_phase(machine_name, "Failed", resource_version=resource_version)
    wait_for_node_ready(machine_name, 600)
    before = ssh_registration_snapshot(machine_name)
    if before["phase"] != "installing" or not before["pid"].isdigit() or int(before["pid"]) <= 0:
        die("blocked daemon asset did not leave an incomplete install with a running node")
    # Only remove the obstacle. Machina's ordinary Failed requeue retries SSH;
    # no manual bootstrap, reset, Node deletion, or status forcing is involved.
    ssh_cmd(f"sudo rmdir {DAEMON_BIN_DIR}/unbounded-agent-daemon-recovery.sh")
    machine = wait_for_ssh_machine_phase(machine_name, "Ready")
    wait_for_node_ready(machine_name, 180)
    after = ssh_registration_snapshot(machine_name)
    assert_ssh_retry(before, after)
    nodes = json.loads(kubectl_capture(["get", "nodes", "-o", "json"]))["items"]
    if assert_ssh_registration(machine_name, hostname, machine, nodes) != before["nodeUID"]:
        die("SSH registration replaced the Node after retry")
    if ssh_capture("hostname").strip() != hostname:
        die("SSH provisioning changed the OS hostname")
    log(json.dumps({"machine": machine_name, "osHostname": hostname,
                    "failureResourceVersion": failed["metadata"]["resourceVersion"],
                    "before": before, "after": after}))
    log("SSH registration and controller retry preserved the OS hostname, Node UID, install ID, PID and applied config")


def run_ssh_registration(node_config: NodeConfig) -> None:
    if HOST_BASE_OS not in ("ubuntu2404", "ubuntu2604") or isolation_mode() != "nspawn":
        die("ssh-registration requires a conventional Ubuntu host in nspawn mode")
    if node_config != load_node_config(None) or os.environ.get("AGENT_URL"):
        die("ssh-registration requires the default node config and branch-built agent")
    agent_url = prepare_agent_artifacts()
    httpd = HTTPServer((VM_GATEWAY, SERVE_PORT), _make_handler(str(VM_DIR)))
    Thread(target=httpd.serve_forever, daemon=True).start()
    try:
        _run_ssh_registration_inner(agent_url)
    finally:
        httpd.shutdown()
        httpd.server_close()


def run_agent_recovery(node_config: NodeConfig) -> None:
    """Inject a late bootstrap failure, then retry the identical generated input."""
    previous = os.environ.get("E2E_BOOTSTRAP_RECOVERY")
    os.environ["E2E_BOOTSTRAP_RECOVERY"] = "1"
    try:
        run_agent(node_config)
    finally:
        if previous is None:
            os.environ.pop("E2E_BOOTSTRAP_RECOVERY", None)
        else:
            os.environ["E2E_BOOTSTRAP_RECOVERY"] = previous


def prepare_agent_artifacts() -> str:
    """Build agent artifacts and return the URL that serves the tarball."""
    VM_DIR.mkdir(parents=True, exist_ok=True)

    # Build agent binary and package as tarball
    log("Building unbounded-agent...")
    agent_bin = REPO_ROOT / "bin" / "unbounded-agent"
    run(["go", "build", "-o", str(agent_bin), str(REPO_ROOT / "cmd" / "agent" / "main.go")],
        env={**os.environ, "GOOS": "linux", "GOARCH": "amd64"})
    log(f"Agent binary built: {agent_bin}")

    log("Rendering manifests for embedded fs...")
    run(["make", "machina-manifests", "net-manifests"], cwd=str(REPO_ROOT))

    log("Building kubectl-unbounded...")
    kubectl_unbounded_bin = Path(KUBECTL_UNBOUNDED)
    run(["go", "build", "-o", str(kubectl_unbounded_bin),
         str(REPO_ROOT / "cmd" / "kubectl-unbounded" / "main.go")])
    log(f"kubectl-unbounded binary built: {kubectl_unbounded_bin}")

    log("Packaging agent binary as tarball...")
    agent_tarball = VM_DIR / "unbounded-agent-linux-amd64.tar.gz"
    run(["tar", "-czf", str(agent_tarball), "-C", str(REPO_ROOT / "bin"), "unbounded-agent"])
    log(f"Agent tarball: {agent_tarball}")

    # Ignition writes files declaratively and cannot extract an archive, so the
    # bare binary is served alongside the tarball. It is staged unconditionally
    # rather than per host, so that the two paths serve the same build.
    shutil.copy2(agent_bin, VM_DIR / "unbounded-agent")

    # Serve the tarball over HTTP
    runner_ip = VM_GATEWAY
    agent_url = f"http://{runner_ip}:{SERVE_PORT}/unbounded-agent-linux-amd64.tar.gz"
    return agent_url


def kubernetes_server_version() -> str:
    """Return the normalized Kubernetes server version for the active cluster."""
    version_raw = capture([KUBECTL, "version", "-o", "json"])
    version_info = json.loads(version_raw)
    kube_version = version_info.get("serverVersion", {}).get("gitVersion", "")
    if not kube_version:
        die("could not determine Kubernetes server gitVersion")
    if not kube_version.startswith("v"):
        kube_version = "v" + kube_version
    return kube_version


def build_agent_artifacts_builder() -> None:
    """Build the offline artifact builder binary."""
    log("Building agent-artifacts-builder...")
    run(["go", "build", "-o", AGENT_ARTIFACTS_BUILDER,
         str(REPO_ROOT / "cmd" / "agent-artifacts-builder" / "main.go")])


def offline_artifact_manifest(kube_version: str, container_images: list[str] | None = None) -> dict[str, Any]:
    """Return a manifest for an e2e offline bootstrap artifact bundle."""
    manifest: dict[str, Any] = {
        "versions": {
            "kubernetes": kube_version,
            "containerd": "2.3.7",
            "runc": "1.5.0",
            "cni": "1.5.1",
            "crictl": _crictl_version_for_kubernetes(kube_version),
            "coredns": "1.12.3",
        },
    }
    if container_images is not None:
        manifest["containerImages"] = sorted(set(container_images))
    return manifest


def default_offline_container_images(kube_version: str) -> list[str]:
    """Return the agent's default offline container images for e2e bundles."""
    return [
        "mcr.microsoft.com/oss/v2/kubernetes/pause:3.9",
        f"mcr.microsoft.com/oss/v2/kubernetes/kube-proxy:{kube_version}",
    ]


def e2e_offline_container_images(kube_version: str, cluster_images: list[str]) -> list[str]:
    """Return images needed for a blocked-network e2e node to become useful."""
    return sorted(set(default_offline_container_images(kube_version) + cluster_images + [E2E_WORKLOAD_IMAGE]))


def prepare_offline_bootstrap_artifacts(node_config: NodeConfig) -> str:
    """Prepare offline bootstrap artifacts and return an agent config source."""
    oci_ref = node_config.offline_artifacts_oci_ref
    if not OFFLINE_BOOTSTRAP and not oci_ref:
        return ""

    log("Preparing offline bootstrap artifact bundle...")

    kube_version = kubernetes_server_version()

    if oci_ref:
        log(f"Using offline artifact bundle from OCI ref {oci_ref}")
        return oci_ref

    offline_dir = VM_DIR / "offline-bootstrap-artifacts" / kube_version
    if offline_dir.exists():
        shutil.rmtree(offline_dir)
    offline_dir.parent.mkdir(parents=True, exist_ok=True)

    if not oci_ref:
        build_agent_artifacts_builder()

        manifest_path = VM_DIR / "offline-bootstrap-manifest.json"
        manifest_path.write_text(json.dumps(offline_artifact_manifest(kube_version), indent=2))

        arch = "amd64"
        log(f"Building offline artifact bundle for Kubernetes {kube_version} ({arch})...")
        run([
            AGENT_ARTIFACTS_BUILDER,
            "--output-dir", str(offline_dir),
            "--manifest", str(manifest_path),
            "--arch", arch,
        ])

    tarball = VM_DIR / "offline-bootstrap-artifacts.tar.gz"
    if tarball.exists():
        tarball.unlink()
    run(["tar", "-czf", str(tarball), "-C", str(offline_dir.parent), kube_version])

    log("Copying offline artifact bundle to VM...")
    scp_cmd(str(tarball), f"{SSH_TARGET}:/tmp/offline-bootstrap-artifacts.tar.gz")
    # Not under the agent's host root: reset removes that once it is empty, and
    # files the harness left there would keep it.
    ssh_cmd(f"sudo rm -rf {OFFLINE_ARTIFACTS_DIR} && sudo mkdir -p {OFFLINE_ARTIFACTS_DIR}")
    ssh_cmd(f"sudo tar -xzf /tmp/offline-bootstrap-artifacts.tar.gz -C {OFFLINE_ARTIFACTS_DIR}")

    source = f"file://{OFFLINE_ARTIFACTS_DIR}/{kube_version}"
    log(f"Offline artifact source installed on VM: {source}")
    return source


def start_local_artifact_registry() -> str:
    """Start a local OCI registry for mirrored offline bootstrap artifacts."""
    if shutil.which(CONTAINER_ENGINE) is None:
        die(f"{CONTAINER_ENGINE} is required but not found in PATH")

    registry = f"{VM_GATEWAY}:{LOCAL_ARTIFACT_REGISTRY_PORT}"
    run_quiet([CONTAINER_ENGINE, "rm", "-f", LOCAL_ARTIFACT_REGISTRY_NAME], check=False)
    run([
        CONTAINER_ENGINE,
        "run",
        "-d",
        "--name",
        LOCAL_ARTIFACT_REGISTRY_NAME,
        "--restart",
        "no",
        "-p",
        f"{registry}:5000",
        "registry:2",
    ])

    deadline = time.time() + 30
    while time.time() < deadline:
        result = subprocess.run(
            ["curl", "-fsS", f"http://{registry}/v2/"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        if result.returncode == 0:
            log(f"Local artifact registry is ready at {registry}")
            return registry
        time.sleep(1)

    die(f"timed out waiting for local artifact registry at {registry}")


def mirror_oci_refs_to_local_registry(configs: list[NodeConfig]) -> list[NodeConfig]:
    """Mirror configured OCI refs to a local e2e registry."""
    blocked_network = any(cfg.block_external_network for cfg in configs)
    if not any(cfg.offline_artifacts_oci_ref or cfg.rootfs_oci_image for cfg in configs) and not blocked_network:
        return configs

    registry = start_local_artifact_registry()
    mirrored: dict[str, str] = {}
    out: list[NodeConfig] = []
    e2e_offline_ref = ""

    if blocked_network:
        e2e_offline_ref = build_e2e_offline_artifact_bundle(registry, cluster_preload_images())

    for cfg in configs:
        offline_ref = cfg.offline_artifacts_oci_ref
        rootfs_ref = cfg.rootfs_oci_image
        if cfg.block_external_network:
            if not rootfs_ref:
                die(f"node config {cfg.name!r} blocks external network but does not set offlineRootfsOCIImage")
            offline_ref = e2e_offline_ref
        elif offline_ref:
            source_ref = offline_ref
            local_ref = mirrored.get(source_ref)
            if local_ref is None:
                local_ref = local_artifact_ref(registry, source_ref)
                log(f"Mirroring offline artifacts {source_ref} -> {local_ref}")
                oras_copy(source_ref, local_ref)
                mirrored[source_ref] = local_ref
            offline_ref = local_ref

        if rootfs_ref:
            source_ref = rootfs_ref
            local_ref = mirrored.get(source_ref)
            if local_ref is None:
                local_ref = local_rootfs_ref(registry, source_ref)
                log(f"Mirroring rootfs image {source_ref} -> {local_ref}")
                oras_copy(source_ref, local_ref)
                mirrored[source_ref] = local_ref
            rootfs_ref = local_ref

        out.append(replace(
            cfg,
            offline_artifacts_oci_ref=offline_ref,
            rootfs_oci_image=rootfs_ref,
        ))

    return out


def build_e2e_offline_artifact_bundle(registry: str, cluster_images: list[str]) -> str:
    """Build and push e2e offline bundles for bootstrap and repave versions."""
    current_version = kubernetes_server_version()
    target_version = _next_patch_version(current_version)

    build_agent_artifacts_builder()
    for kube_version in (current_version, target_version):
        build_one_e2e_offline_artifact_bundle(registry, kube_version, cluster_images)

    return f"oci://{registry}/unbounded/bootstrap-artifacts:e2e-k8s-{{{{ .KubernetesVersionNoV }}}}"


def build_one_e2e_offline_artifact_bundle(registry: str, kube_version: str, cluster_images: list[str]) -> str:
    """Build and push one e2e offline artifact bundle version."""
    image_refs = e2e_offline_container_images(kube_version, cluster_images)
    output_dir = VM_DIR / "offline-bootstrap-artifacts-e2e" / kube_version
    manifest_path = VM_DIR / f"offline-bootstrap-manifest-e2e-{kube_version}.json"
    local_ref = f"oci://{registry}/unbounded/bootstrap-artifacts:e2e-k8s-{kube_version.removeprefix('v')}"

    if output_dir.exists():
        shutil.rmtree(output_dir)
    output_dir.parent.mkdir(parents=True, exist_ok=True)
    manifest_path.write_text(json.dumps(offline_artifact_manifest(kube_version, image_refs), indent=2))

    log(f"Building e2e offline artifact bundle for Kubernetes {kube_version} with cluster and workload images:")
    for image in image_refs:
        log(f"  {image}")

    run([
        AGENT_ARTIFACTS_BUILDER,
        "--output-dir", str(output_dir),
        "--legal-files-dir", str(REPO_ROOT),
        "--manifest", str(manifest_path),
        "--arch", "amd64",
        "--oci-ref", local_ref,
    ])

    log(f"Built e2e offline artifact bundle {local_ref}")
    return local_ref


def local_artifact_ref(registry: str, source_ref: str) -> str:
    """Return the local registry ref used for a mirrored artifact bundle."""
    _name, tag = split_tagged_oci_ref(source_ref, "offline artifact OCI ref")
    return f"oci://{registry}/unbounded/bootstrap-artifacts:{tag}"


def local_rootfs_ref(registry: str, source_ref: str) -> str:
    """Return the local registry ref used for a mirrored rootfs image."""
    name, tag = split_tagged_oci_ref(source_ref, "rootfs OCI image")
    repo = name.split("/", 1)[1] if "/" in name else name
    repo = re.sub(r"[^a-z0-9._/-]+", "-", repo.lower()).strip("/") or "rootfs"
    return f"{registry}/rootfs/{repo}:{tag}"


def split_tagged_oci_ref(ref: str, label: str) -> tuple[str, str]:
    ref = ref.removeprefix("oci://")
    last = ref.rsplit("/", 1)[-1]
    if ":" not in last:
        die(f"{label} must include a tag: {ref}")
    name, tag = ref.rsplit(":", 1)
    if not name or not tag:
        die(f"{label} must include a non-empty image name and tag: {ref}")
    return name, tag


def oras_copy(source_ref: str, target_ref: str) -> None:
    maybe_oras_login(source_ref)
    maybe_oras_login(target_ref)

    cmd = [ensure_oras(), "copy"]
    if is_plain_http_oci_ref(source_ref):
        cmd.append("--from-plain-http")
    if is_plain_http_oci_ref(target_ref):
        cmd.append("--to-plain-http")
    cmd.extend([source_ref.removeprefix("oci://"), target_ref.removeprefix("oci://")])
    run(cmd)


def cluster_preload_images() -> list[str]:
    """Return cluster DaemonSet images that blocked-network nodes must preload."""
    result = subprocess.run(
        [KUBECTL, "get", "daemonsets", "-n", "kube-system", "-o", "json"],
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        die(f"failed to list kube-system DaemonSets: {result.stderr.strip()}")

    images: set[str] = set()
    daemonsets = json.loads(result.stdout).get("items", [])
    for daemonset in daemonsets:
        pod_spec = daemonset.get("spec", {}).get("template", {}).get("spec", {})
        for field in ("initContainers", "containers"):
            for container in pod_spec.get(field, []) or []:
                image = container.get("image", "")
                if image:
                    images.add(image)

    return sorted(images)


def is_plain_http_oci_ref(ref: str) -> bool:
    ref = ref.removeprefix("oci://")
    return (
        ref.startswith(f"{VM_GATEWAY}:{LOCAL_ARTIFACT_REGISTRY_PORT}/")
        or ref.startswith("localhost:")
        or ref.startswith("127.0.0.1:")
    )


def oci_registry_host(ref: str) -> str:
    return ref.removeprefix("oci://").split("/", 1)[0]


def maybe_oras_login(ref: str) -> None:
    registry = oci_registry_host(ref)
    if registry != "ghcr.io" or registry in ORAS_LOGGED_IN_REGISTRIES:
        return

    token = os.environ.get("GITHUB_TOKEN", "")
    if not token:
        return

    log("Logging into ghcr.io for offline e2e artifact mirror...")
    result = subprocess.run(
        [ensure_oras(), "login", "ghcr.io", "-u", "github-actions", "--password-stdin"],
        input=token,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        die("oras login to ghcr.io failed")

    ORAS_LOGGED_IN_REGISTRIES.add(registry)


def ensure_oras() -> str:
    """Return an oras CLI path, installing it locally if needed."""
    if shutil.which("oras"):
        return "oras"
    if Path(ORAS).exists():
        return ORAS

    log("Installing oras CLI...")
    run(
        ["go", "install", "oras.land/oras/cmd/oras@v1.3.0"],
        env={**os.environ, "GOBIN": str(REPO_ROOT / "bin")},
    )
    if not Path(ORAS).exists():
        die(f"oras install did not produce expected binary: {ORAS}")
    return ORAS


def _crictl_version_for_kubernetes(kube_version: str) -> str:
    match = re.match(r"^v?(\d+)\.(\d+)", kube_version)
    if not match:
        die(f"invalid Kubernetes version for crictl derivation: {kube_version}")
    return f"{match.group(1)}.{match.group(2)}.0"


def _make_handler(directory: str) -> type:
    """Create a SimpleHTTPRequestHandler bound to *directory*."""
    class Handler(SimpleHTTPRequestHandler):
        def __init__(self, *args: Any, **kwargs: Any) -> None:
            super().__init__(*args, directory=directory, **kwargs)
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            pass  # suppress request logs
    return Handler


def agent_binary_url_and_digest() -> tuple[str, str]:
    """Return the URL and SHA-256 of the bare agent binary served to the VM,
    which Ignition fetches and verifies, since it cannot extract an archive."""
    binary = VM_DIR / "unbounded-agent"
    if not binary.exists():
        die(f"Agent binary not staged: {binary}. Run prepare_agent_artifacts first.")

    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    serve_base = os.environ.get("IGNITION_SERVE_BASE", f"http://{VM_GATEWAY}:{SERVE_PORT}")

    return f"{serve_base}/unbounded-agent", digest


def _bootstrap_via_ignition(node_config: NodeConfig, api_server: str,
                            local_api_server: str, *, reinstall: bool = False) -> None:
    """Render an Ignition config, boot the VM with it, and wait for bootstrap,
    as an Ignition host does in production: nothing is delivered over SSH."""
    ssh_pub_key = _ensure_vm_ssh_key()
    binary_url, binary_digest = agent_binary_url_and_digest()

    args = [
        KUBECTL_UNBOUNDED, "machine", "manual-bootstrap",
        AGENT_MACHINE_NAME,
        "--site", E2E_SITE_NAME,
        "--variant", "ignition",
        "--agent-url", binary_url,
        "--agent-sha256", binary_digest,
        *node_config_bootstrap_args(node_config),
    ]
    if node_config.offline_artifacts_oci_ref:
        args.extend(["--offline-artifacts-source", node_config.offline_artifacts_oci_ref])

    log("Generating Ignition config with kubectl-unbounded machine manual-bootstrap...")
    log_active_node_config(node_config)
    doc = json.loads(capture(args))

    def adjust(agent_config: dict) -> None:
        # The kubeconfig names a loopback address the VM cannot reach.
        kubelet = agent_config["Kubelet"]
        kubelet["ApiServer"] = kubelet["ApiServer"].replace(local_api_server, api_server)
        if node_config.kubelet_configuration:
            kubelet["Configuration"] = node_config.kubelet_configuration

    patch_ignition_agent_config(doc, adjust)
    doc = add_ignition_harness_access(doc, ssh_pub_key, qemu_mac_address())

    previous_invocation = ""

    if reinstall:
        # Same disk, same boot: reinstall proves a reset host can be provisioned
        # again, and the caller checks the boot id.
        previous_invocation = _reinstall_ignition_payload(doc)
    else:
        # An Ignition host defers its launch to here, so nothing else has
        # stopped the previous VM, whose overlay is about to be recreated.
        _stop_qemu()
        launch_ignition_vm(json.dumps(doc, indent=2))

    _wait_for_ignition_bootstrap(previous_invocation)


def _reinstall_ignition_payload(doc: dict[str, Any]) -> str:
    """Install the agent's payloads on a reset host without rerunning Ignition,
    and return the bootstrap unit's invocation id from before it starts.

    Identity, networking and SSH access must survive reset, so only the agent's
    binary, config and unit are delivered, and the config has to hold exactly
    those plus the harness's own additions.
    """
    agent_files = {
        DAEMON_BINARY,
        "/etc/unbounded/agent/config.json",
    }
    harness_files = {"/etc/hostname", f"/etc/systemd/network/{IGNITION_NETWORK_UNIT}"}
    files = {item["path"]: item for item in doc["storage"]["files"]}
    if set(files) - harness_files != agent_files:
        die(f"Ignition payload paths {sorted(set(files) - harness_files)} are not the agent's {sorted(agent_files)}")
    units = {u["name"]: u for u in doc["systemd"]["units"]}
    if set(units) - {"waagent.service"} != {IGNITION_BOOTSTRAP_UNIT}:
        die(f"Ignition units {sorted(units)} are not the bootstrap unit and the harness's own")

    for index, destination in enumerate(sorted(agent_files)):
        item = files[destination]
        content = _decode_ignition_source(item["contents"]["source"])
        if content is not None:
            local = VM_DIR / f"reinstall-{index}"
            local.write_text(content)
            local.chmod(0o600)
        elif destination.endswith("/bin/unbounded-agent"):
            local = VM_DIR / "unbounded-agent"
        else:
            die(f"unsupported reinstall payload source for {destination}")
        remote = f"/var/tmp/unbounded-reinstall-{index}"
        scp_cmd(str(local), f"{SSH_TARGET}:{remote}")
        ssh_cmd(f"sudo install -D -m {item['mode']:o} {remote} {destination} && rm {remote}")

    unit = units[IGNITION_BOOTSTRAP_UNIT]
    local = VM_DIR / "reinstall-bootstrap.service"
    local.write_text(unit["contents"])

    # Read before starting. If reset did not stop this unit, starting it does
    # nothing, and the wait would otherwise accept the previous run.
    previous = bootstrap_unit_state(time.monotonic() + 30).get("InvocationID", "")

    scp_cmd(str(local), f"{SSH_TARGET}:/var/tmp/unbounded-reinstall.service")
    ssh_cmd(f"sudo install -m 0644 /var/tmp/unbounded-reinstall.service "
            f"/etc/systemd/system/{IGNITION_BOOTSTRAP_UNIT} && "
            "rm /var/tmp/unbounded-reinstall.service && "
            "sudo systemctl daemon-reload && "
            f"sudo systemctl enable --now --no-block {IGNITION_BOOTSTRAP_UNIT}")

    return previous


def bootstrap_unit_state(deadline: float) -> dict[str, str]:
    """Return the first-boot unit's ActiveState, InvocationID, Result and
    NRestarts. systemd gives each start a new InvocationID."""
    result = bounded_ssh(f"systemctl show {IGNITION_BOOTSTRAP_UNIT} "
                         "-p ActiveState -p InvocationID -p Result -p NRestarts", deadline)
    if result.returncode != 0:
        return {"ActiveState": "unreachable"}
    return dict(line.split("=", 1) for line in result.stdout.splitlines() if "=" in line)


def settled_bootstrap_unit(deadline: float, previous_invocation: str = "") -> dict[str, str]:
    """Wait for the first-boot unit to be active or failed in a run other than
    *previous_invocation*, and return its state.

    The unit is a oneshot with RemainAfterExit=yes, so it stays active after a
    run, and starting it again does nothing. Waiting for "active" alone accepts
    the previous run, so the invocation id has to change as well.
    """
    state: dict[str, str] = {}
    while time.monotonic() < deadline:
        state = bootstrap_unit_state(deadline)
        if (state.get("ActiveState") in ("active", "failed")
                and state.get("InvocationID", "") != previous_invocation):
            break
        time.sleep(5)
    return state


def _wait_for_ignition_bootstrap(previous_invocation: str = "") -> None:
    """Wait for the first-boot bootstrap unit to finish, and report if it fails.
    It retries indefinitely, so a failure is a unit that never leaves
    activating. Its journal is the only output on this path."""
    unit = IGNITION_BOOTSTRAP_UNIT
    log(f"Waiting for {unit} to complete...")

    state = settled_bootstrap_unit(time.monotonic() + 1200, previous_invocation)
    journal = bounded_ssh(f"sudo journalctl -u {unit} --no-pager -n 80", time.monotonic() + 30).stdout
    LOGS_DIR.mkdir(parents=True, exist_ok=True)
    (LOGS_DIR / "ignition-bootstrap.log").write_text(journal)

    active, result = state.get("ActiveState", ""), state.get("Result", "")
    if active != "active" or result not in ("success", ""):
        log(journal)
        die(f"{unit} did not complete: ActiveState={active or 'unknown'} Result={result}")

    log(f"{unit} completed")


def _run_agent_inner(agent_url: str, node_config: NodeConfig, *, reinstall: bool = False) -> None:
    """Core logic for run-agent (after HTTP server is up)."""

    # Determine the Kind control-plane IP so connectivity checks have the
    # correct address even when the local kubeconfig uses 127.0.0.1.
    log(f"Resolving Kind control-plane IP for '{KIND_CLUSTER_NAME}'...")
    api_server = kind_api_server_url()
    log(f"API server: {api_server}")

    # Create bootstrap token.
    # Add the daemon-specific bootstrap group so Machina can approve the
    # daemon controller CSR after kubelet bootstrap completes.
    log("Creating bootstrap token...")
    token_id = secrets.token_hex(3)
    token_secret = secrets.token_hex(8)
    token_expiration = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 24 * 60 * 60))
    (VM_DIR / "token-id").write_text(token_id)
    bootstrap_group = "system:bootstrappers:unbounded-agent-daemons"

    token_manifest = json.dumps({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": f"bootstrap-token-{token_id}",
            "namespace": "kube-system",
            "labels": {
                "unbounded-cloud.io/site": E2E_SITE_NAME,
            },
        },
        "type": "bootstrap.kubernetes.io/token",
        "data": {
            "token-id": _b64(token_id),
            "token-secret": _b64(token_secret),
            "expiration": _b64(token_expiration),
            "usage-bootstrap-authentication": _b64("true"),
            "usage-bootstrap-signing": _b64("true"),
            "auth-extra-groups": _b64(bootstrap_group),
        },
    })
    kubectl(["apply", "-f", "-"], input=token_manifest.encode())
    log("Bootstrap token created")

    # Generate bootstrap script via kubectl-unbounded.
    # manual-bootstrap auto-detects the API server, CA cert, Kubernetes
    # version, and cluster DNS from the active kubeconfig. The bootstrap
    # token is resolved via the site label on the secret.
    log("Generating bootstrap script with kubectl-unbounded machine manual-bootstrap...")
    log_active_node_config(node_config)

    # Capture the local API server URL from the kubeconfig (typically
    # https://127.0.0.1:<port> for Kind) so we can replace it with the
    # VM-reachable container IP after generating the script.
    # Use --minify to scope to the current context only, avoiding picking up
    # the wrong cluster when multiple contexts exist in the kubeconfig.
    local_api_server = kubectl_capture([
        "config", "view", "--minify", "--raw",
        "-o", "jsonpath={.clusters[0].cluster.server}",
    ])
    if not local_api_server:
        die("Could not determine local API server URL from kubeconfig")

    if host_image().provisioning == "ignition":
        _bootstrap_via_ignition(node_config, api_server, local_api_server, reinstall=reinstall)
        return

    # Wait for cloud-init and verify connectivity before preparing optional
    # offline artifacts because preparing them copies files to the VM.
    log("Waiting for cloud-init to complete on VM...")
    wait_for_cloud_init()

    log("Verifying VM can reach agent download URL...")
    ssh_cmd(f"curl -fsSL --connect-timeout 10 -o /dev/null {agent_url}")

    log("Verifying VM can reach Kind API server...")
    ssh_cmd(f"curl -fsSk --connect-timeout 10 {api_server}/healthz")

    offline_source = prepare_offline_bootstrap_artifacts(node_config)

    bootstrap_args = [
        KUBECTL_UNBOUNDED, "machine", "manual-bootstrap",
        AGENT_MACHINE_NAME,
        "--site", E2E_SITE_NAME,
        *node_config_bootstrap_args(node_config),
    ]
    if offline_source:
        bootstrap_args.extend(["--offline-artifacts-source", offline_source])

    bootstrap_script = capture(bootstrap_args)
    bootstrap_script = inject_kubelet_configuration(bootstrap_script, node_config)

    # The kubeconfig uses a localhost address that is not reachable from the VM.
    # Patch the generated script to use the Kind container IP instead.
    if local_api_server in bootstrap_script:
        log(f"Patching bootstrap script: replacing {local_api_server} -> {api_server}")
        bootstrap_script = bootstrap_script.replace(local_api_server, api_server)
    else:
        log(f"[WARN] Local API server {local_api_server!r} not found in bootstrap script; "
            f"VM may not be able to reach the API server")

    bootstrap_script_path = VM_DIR / "bootstrap.sh"
    bootstrap_script_path.write_text(bootstrap_script)
    bootstrap_script_path.chmod(0o600)
    log(f"Bootstrap script written to {bootstrap_script_path}")

    bootstrap_preflight_script = bootstrap_script.replace(
        'echo "Running unbounded-agent start..."\n"${AGENT_BIN}" start ${_START_ARGS}',
        textwrap.dedent("""\
        echo "Running unbounded-agent preflight..."
        "${AGENT_BIN}" preflight ${_START_ARGS} --output text | tee /tmp/unbounded-agent-preflight.txt
        "${AGENT_BIN}" preflight ${_START_ARGS} --output json > /tmp/unbounded-agent-preflight.json
        echo "Running unbounded-agent start..."
        "${AGENT_BIN}" start ${_START_ARGS}"""),
    )
    if bootstrap_preflight_script == bootstrap_script:
        die("failed to inject unbounded-agent preflight into bootstrap script")

    bootstrap_script = bootstrap_preflight_script
    bootstrap_script_path.write_text(bootstrap_script)

    # Copy bootstrap script to VM and execute it.
    log("Copying bootstrap script to VM...")
    scp_cmd(str(bootstrap_script_path), f"{SSH_TARGET}:/tmp/bootstrap.sh")
    ssh_cmd("chmod +x /tmp/bootstrap.sh")

    log("Running bootstrap script on VM...")
    log("This will download the agent, bootstrap the node, and join it to the Kind cluster.")
    env_prefix = f"AGENT_URL={agent_url} AGENT_DEBUG={AGENT_DEBUG}"
    if os.environ.get("E2E_BOOTSTRAP_RECOVERY") == "1":
        # Make a daemon asset unwritable after ownership admission. The node
        # stage precedes the failing asset write, without a production failpoint.
        inject_late_bootstrap_failure()
        result = subprocess.run([
            "timeout", "1200", "ssh", *SSH_OPTS, SSH_TARGET,
            f"sudo {env_prefix} /tmp/bootstrap.sh",
        ], check=False)
        if result.returncode == 0:
            die("blocked daemon asset did not interrupt initial bootstrap")
        snapshot = bounded_ssh(
            "sudo cat /var/lib/unbounded/agent/install-state.json; "
            "systemctl show systemd-nspawn@kube1.service --property=MainPID --value",
            time.monotonic() + 30, check=True).stdout
        state_text, pid = snapshot.rstrip().rsplit("\n", 1)
        before = json.loads(state_text)
        # The record says only that an installation is under way. It deliberately
        # does not say how far it got, because that would be a claim about the
        # host that could stop being true. What proves the failure landed late
        # is the host itself: the node is up, so the retry has to converge
        # around a running machine rather than rebuild underneath it.
        if before["phase"] != "installing" or not pid.isdigit() or int(pid) <= 0:
            die(f"bootstrap did not fail with a running node: {snapshot}")

        # The applied config records what actually configured the running node.
        # Retry with a changed node label: admission still allows it, because
        # labels are deliberately outside the installation fingerprint, but the
        # node was started before the change and never saw it. Re-persisting it
        # here would read as "no drift" forever after. The retry reapplies the
        # node stage like every other, so what keeps the record still is that
        # the node is already running with the old configuration and the label
        # change is not one the stage acts on.
        applied_config = "/etc/unbounded/agent/kube1-applied-config.json"
        before_applied = bounded_ssh(
            f"sudo sha256sum {applied_config}", time.monotonic() + 30, check=True).stdout.split()[0]

        def add_retry_label(agent_config: dict) -> None:
            agent_config["Kubelet"].setdefault("Labels", {})["e2e.unbounded.test/retry"] = "changed"

        retry_script = patch_agent_config(bootstrap_script, add_retry_label)
        if retry_script == bootstrap_script:
            die("failed to change a node label for the bootstrap retry")

        retry_script_path = VM_DIR / "bootstrap-retry.sh"
        retry_script_path.write_text(retry_script)
        retry_script_path.chmod(0o600)
        scp_cmd(str(retry_script_path), f"{SSH_TARGET}:/tmp/bootstrap-retry.sh")
        ssh_cmd("chmod +x /tmp/bootstrap-retry.sh")

        ssh_cmd(f"sudo rmdir {DAEMON_BIN_DIR}/unbounded-agent-daemon-recovery.sh")
        run(["timeout", "1200", "ssh", *SSH_OPTS, SSH_TARGET,
             f"sudo {env_prefix} /tmp/bootstrap-retry.sh"])
        after_text = bounded_ssh(
            "sudo cat /var/lib/unbounded/agent/install-state.json; "
            "systemctl show systemd-nspawn@kube1.service --property=MainPID --value",
            time.monotonic() + 30, check=True).stdout
        state_text, after_pid = after_text.rstrip().rsplit("\n", 1)
        after = json.loads(state_text)
        if after["installID"] != before["installID"] or after["phase"] != "complete" or after_pid != pid:
            die("bootstrap retry changed ownership or restarted the running node")

        after_applied = bounded_ssh(
            f"sudo sha256sum {applied_config}", time.monotonic() + 30, check=True).stdout.split()[0]
        if after_applied != before_applied:
            die("bootstrap retry overwrote the applied config with a label the running node never saw")

        log("Retry converged around the running node, preserving installation, nspawn PID and applied config")
        return
    run([
        "timeout", "1200",
        "ssh", *SSH_OPTS, "-o", "ServerAliveInterval=30", SSH_TARGET,
        f"sudo {env_prefix} /tmp/bootstrap.sh",
    ])

    log("Copying preflight reports from VM...")
    scp_from_vm("/tmp/unbounded-agent-preflight.txt", VM_DIR / "unbounded-agent-preflight.txt")
    scp_from_vm("/tmp/unbounded-agent-preflight.json", VM_DIR / "unbounded-agent-preflight.json")


# ---------------------------------------------------------------------------
# wait-for-node
# ---------------------------------------------------------------------------
# Credential fields that appear in kubeconfigs and unit environments, on top of
# the bootstrap tokens and JSON token fields isolation_report.redact removes.
_YAML_SECRET = re.compile(r"(?m)^(\s*(?:token|client-key-data|password):\s*)\S+")


def redact_diagnostics(text: str) -> str:
    """Remove bootstrap tokens and kubeconfig credentials from remote output
    before it is printed: the journals of the agent can include them."""
    return _YAML_SECRET.sub(r"\1<redacted>", isolation_report.redact(text))


def dump_node_stack_diagnostics() -> None:
    """Print what is needed to see why a Node did not register: unit state and
    journals on the host and the state of a mode change, and for container mode
    the runc state, the in-container kubelet and containerd journals and the
    OCI bundle. Every query is best effort and nothing here can fail the run. A
    mode with its own runtime adds its queries here."""
    runc = CONTAINER_RUNC
    queries = [
        ("failed host units", "sudo systemctl --failed --no-legend"),
        ("node stack units", "sudo systemctl list-units --no-legend --all "
                             "'unbounded-*.service' 'systemd-nspawn@*.service'"),
        ("agent and node unit journals", "sudo journalctl --no-pager -n 120 -u 'unbounded-*' -u 'systemd-nspawn@*'"),
        ("host kubelet", "sudo systemctl status kubelet.service --no-pager -l 2>&1 | tail -30"),
        ("isolation migration journals and reprovision handoff",
         f"sudo sh -c 'for f in {IN_PLACE_JOURNAL} "
         f"{REPROVISION_DIR}/journal.json; do echo == $f; cat $f 2>&1; echo; done; "
         f"ls -la {REPROVISION_DIR} 2>&1; "
         f"systemctl status {REPROVISION_UNIT} --no-pager -l 2>&1 | tail -30'"),
        ("cgroup controllers", "cat /sys/fs/cgroup/cgroup.controllers; stat -fc %T /sys/fs/cgroup"),
        ("kernel messages", "sudo dmesg 2>/dev/null | tail -30"),
    ]
    if isolation_mode() == "container":
        queries += [
            ("runc list", f"sudo {runc} list"),
            ("runc state", f"for c in $(sudo {runc} list -q); do sudo {runc} state $c; done"),
            ("in-container unit status",
             f"for c in $(sudo {runc} list -q); do echo == $c; "
             f"sudo {runc} exec $c systemctl --failed --no-legend 2>&1; "
             f"sudo {runc} exec $c systemctl status kubelet containerd --no-pager -l 2>&1 | tail -60; done"),
            ("in-container journals",
             f"for c in $(sudo {runc} list -q); do echo == $c; "
             f"sudo {runc} exec $c journalctl --no-pager -n 150 -u kubelet -u containerd 2>&1; done"),
            ("container mountinfo", f"for c in $(sudo {runc} list -q); do echo == $c; "
                                    f"sudo {runc} exec $c cat /proc/self/mountinfo 2>&1 | tail -40; done"),
            ("container bpffs mounts", f"mount -t bpf 2>&1 | grep {CONTAINER_BPFFS_BASE} || true"),
            ("container bundle config",
             f"sudo sh -c 'cat {CONTAINER_BUNDLE_BASE}/*/config.json 2>/dev/null | head -c 6000'"),
        ]
    for title, command in queries:
        try:
            result = ssh_capture_quiet(command)
            out = (result.stdout + result.stderr).strip() or f"<no output, exit {result.returncode}>"
        except Exception as exc:  # noqa: BLE001 - diagnostics must never fail the run
            out = f"<query failed: {exc}>"
        print(f"[DIAG]  ---- {title} ----\n{redact_diagnostics(out)}", flush=True)
    for title, args in (("certificate signing requests", ["get", "csr"]), ("nodes", ["get", "nodes", "-o", "wide"])):
        subprocess.run([KUBECTL, *args], check=False)
        print(f"[DIAG]  ---- end {title} ----", flush=True)


def wait_for_node_registered() -> None:
    """Wait for the agent node object to appear."""

    node_timeout = int(os.environ.get("NODE_TIMEOUT", "300"))

    log(f"Waiting for node '{AGENT_MACHINE_NAME}' to appear (timeout: {node_timeout}s)...")
    elapsed = 0
    while elapsed < node_timeout:
        ret = subprocess.run(
            [KUBECTL, "get", "node", AGENT_MACHINE_NAME, "-o", "name"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        if ret.returncode == 0:
            log(f"Node '{AGENT_MACHINE_NAME}' appeared after {elapsed}s")
            return
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) Node not yet visible...")
        time.sleep(5)
        elapsed += 5

    log("Current nodes:")
    subprocess.run([KUBECTL, "get", "nodes", "-o", "wide"], check=False)
    dump_node_stack_diagnostics()
    die(f"Timed out waiting for node '{AGENT_MACHINE_NAME}' after {node_timeout}s")


def wait_for_node() -> None:
    """Wait for the agent node to appear and become Ready."""

    ready_timeout = int(os.environ.get("READY_TIMEOUT", "720"))

    wait_for_node_registered()
    wait_for_node_ready(AGENT_MACHINE_NAME, ready_timeout)

    log("============================================")
    log("  Node join PASSED")
    log("============================================")
    kubectl(["get", "nodes", "-o", "wide"])


# ---------------------------------------------------------------------------
# validate-node-config
# ---------------------------------------------------------------------------
def _assert_expected_node_config(node: dict[str, Any], node_config: NodeConfig) -> None:
    expected_labels = expected_node_labels(node_config)
    expected_taints = expected_node_taints(node_config)

    labels = node.get("metadata", {}).get("labels", {})
    for key, value in expected_labels.items():
        actual = labels.get(key)
        if actual != value:
            die(f"node label mismatch for {key!r}: got {actual!r}, expected {value!r}")

    taints = node.get("spec", {}).get("taints", [])
    for expected in expected_taints:
        if not any(
            taint.get("key") == expected["key"]
            and taint.get("value", "") == expected["value"]
            and taint.get("effect") == expected["effect"]
            for taint in taints
        ):
            die(f"expected node taint not found: {expected}; node taints: {taints}")

    internal_ips = [
        address.get("address")
        for address in node.get("status", {}).get("addresses", [])
        if address.get("type") == "InternalIP"
    ]
    node_ip = expected_node_ip(node_config)
    if node_ip not in internal_ips:
        die(f"node InternalIP mismatch: got {internal_ips}, expected {node_ip!r}")

    kubelet_configuration = node_config.kubelet_configuration or {}
    if "maxPods" in kubelet_configuration:
        expected_max_pods = str(kubelet_configuration["maxPods"])
        actual_max_pods = str(node.get("status", {}).get("capacity", {}).get("pods", ""))
        if actual_max_pods != expected_max_pods:
            die(
                f"node pod capacity mismatch: got {actual_max_pods!r}, "
                f"expected {expected_max_pods!r}"
            )


def validate_node_config(node_config: NodeConfig) -> None:
    """Verify configured node and kubelet settings."""

    log_active_node_config(node_config)
    node = json.loads(kubectl_capture(["get", "node", AGENT_MACHINE_NAME, "-o", "json"]))
    _assert_expected_node_config(node, node_config)
    validate_kubelet_configuration_config(node_config)
    validate_offline_bootstrap_config(node_config)
    validate_additional_host_mounts_config(node_config)
    validate_additional_host_devices_config(node_config)
    validate_local_dns_config(node_config)

    log("============================================")
    log("  Node config validation PASSED")
    log("============================================")
    kubectl(["get", "node", AGENT_MACHINE_NAME, "-o", "wide"])


def validate_kubelet_configuration_config(node_config: NodeConfig) -> None:
    """Verify the kubelet overlay was persisted, rendered, and passed to kubelet."""
    if not node_config.kubelet_configuration:
        return

    log("Validating kubelet configuration overlay...")
    expected_configuration = json.dumps(node_config.kubelet_configuration, sort_keys=True)
    expected_configuration_literal = json.dumps(expected_configuration)
    ssh_cmd(f"""
sudo python3 - <<'PY'
import json
import pathlib
import sys

expected = json.loads({expected_configuration_literal})
paths = sorted(pathlib.Path("/tmp").glob("unbounded-agent-config.*.json"))
paths.append(pathlib.Path("/etc/unbounded/agent/config.json"))
paths.extend(sorted(pathlib.Path("/etc/unbounded/agent").glob("*-applied-config.json")))
for config_path in paths:
    if not config_path.exists():
        continue
    cfg = json.loads(config_path.read_text())
    actual = (cfg.get("Kubelet") or {{}}).get("Configuration") or {{}}
    if actual == expected:
        print(f"Kubelet.Configuration verified in {{config_path}}: {{actual}}")
        break
else:
    sys.exit(f"Kubelet.Configuration {{expected!r}} not found in agent config files")
PY
""")

    machine = active_nspawn_machine()
    machine_root = f"/var/lib/machines/{machine}"
    rendered = ssh_capture(f"sudo cat {machine_root}/var/lib/kubelet/config.yaml")
    for key, value in node_config.kubelet_configuration.items():
        if isinstance(value, bool):
            rendered_value = str(value).lower()
        elif isinstance(value, (int, float)):
            rendered_value = str(value)
        else:
            continue

        expected_line = f"{key}: {rendered_value}"
        if expected_line not in rendered.splitlines():
            die(
                f"generated kubelet config is missing {expected_line!r}; "
                f"full config:\n{rendered}"
            )

    service = ssh_capture(f"sudo cat {machine_root}/etc/systemd/system/kubelet.service")
    if "--config=/var/lib/kubelet/config.yaml" not in service:
        die(f"kubelet service does not reference generated config: {service}")

    log("Kubelet configuration overlay validated")


def validate_local_dns_config(node_config: NodeConfig) -> None:
    """Verify LocalDNS service, listeners, resolver wiring, metrics, and NOTRACK rules."""
    if not node_config.local_dns:
        return

    log(f"Validating {isolation_mode()} LocalDNS...")
    # The in-node unit name and resolv.conf are nspawn facts. Other modes are
    # held to the same-path contract (kubelet config, listeners) only.
    nspawn_only = """systemctl is-active --quiet localdns.service
grep -qx 'nameserver 169.254.10.10' /etc/resolv.conf
""" if isolation_mode() == "nspawn" else ""
    node_exec(nspawn_only + """
grep -qx 'clusterDNS:' /var/lib/kubelet/config.yaml
grep -qx -- '- 169.254.10.11' /var/lib/kubelet/config.yaml
grep -qx 'resolvConf: /etc/unbounded/localdns/resolv.conf' /var/lib/kubelet/config.yaml
curl --silent --fail --noproxy '*' http://169.254.10.10:8181/ready | grep -q OK
curl --silent --fail --noproxy '*' http://169.254.10.11:8181/ready | grep -q OK
""")
    ssh_cmd(r"""
python3 - <<'PY'
import socket
import struct


def query(server, name):
    qname = b''.join(bytes([len(label)]) + label.encode() for label in name.split('.')) + b'\0'
    message = struct.pack('!HHHHHH', 0x1234, 0x0100, 1, 0, 0, 0) + qname + struct.pack('!HH', 1, 1)
    with socket.create_connection((server, 53), timeout=5) as sock:
        sock.sendall(struct.pack('!H', len(message)) + message)
        length = struct.unpack('!H', sock.recv(2))[0]
        response = b''
        while len(response) < length:
            response += sock.recv(length - len(response))
    _, flags, _, answers, _, _ = struct.unpack('!HHHHHH', response[:12])
    if flags & 0xF:
        raise SystemExit(f'DNS query {name} through {server} failed: rcode={flags & 0xF}, answers={answers}')


query('169.254.10.10', 'health-check.localdns.local')
query('169.254.10.11', 'health-check.localdns.local')
PY
""")
    ssh_cmd("sudo ip address show dev localdns | grep -q '169.254.10.10/32'")
    ssh_cmd("sudo ip address show dev localdns | grep -q '169.254.10.11/32'")
    ssh_cmd("""
set -e
rules=$(sudo nft list table ip unbounded_localdns)
test "$(printf '%s\\n' "${rules}" | grep -c 'unbounded-localdns: skip conntrack')" -eq 8
for chain in output prerouting; do
  chain_rules=$(sudo nft list chain ip unbounded_localdns "${chain}")
  for address in 169.254.10.10 169.254.10.11; do
    for protocol in tcp udp; do
      printf '%s\\n' "${chain_rules}" | grep -Eq \
        "ip daddr ${address} ${protocol} dport 53 notrack.*unbounded-localdns: skip conntrack"
    done
  done
done
""")
    ssh_cmd(f"curl --silent --fail --noproxy '*' http://{expected_node_ip(node_config)}:9253/metrics | grep -q '^coredns_build_info'")
    log(f"{isolation_mode()} LocalDNS validation passed")


def validate_offline_bootstrap_config(node_config: NodeConfig) -> None:
    """Verify an offline scenario persisted and staged offline artifacts."""
    if not node_config.offline_artifacts_oci_ref:
        return

    log("Validating offline bootstrap agent config...")
    expected_source = json.dumps(node_config.offline_artifacts_oci_ref)
    ssh_cmd(f"""
sudo python3 - <<'PY'
import json
import pathlib
import sys

expected_source = {expected_source}
paths = sorted(pathlib.Path("/tmp").glob("unbounded-agent-config.*.json"))
paths.append(pathlib.Path("/etc/unbounded/agent/config.json"))
for config_path in paths:
    if not config_path.exists():
        continue
    cfg = json.loads(config_path.read_text())
    offline = cfg.get("OfflineArtifacts") or {{}}
    source = offline.get("Source", "")
    if source == expected_source:
        if "Downloads" in cfg:
            sys.exit("Downloads must not be present when OfflineArtifacts is configured")
        print(f"OfflineArtifacts.Source verified in {{config_path}}: {{source}}")
        break
else:
    sys.exit(f"OfflineArtifacts.Source {{expected_source!r}} not found in bootstrap config files")
PY
""")

    validate_local_registry_served_offline_artifacts(node_config.offline_artifacts_oci_ref)


def validate_local_registry_served_offline_artifacts(oci_ref: str) -> None:
    """Verify the local registry served offline artifact blobs."""
    if shutil.which(CONTAINER_ENGINE) is None:
        die(f"{CONTAINER_ENGINE} is required but not found in PATH")

    ref = oci_ref.removeprefix("oci://")
    registry, rest = ref.split("/", 1)
    if registry != f"{VM_GATEWAY}:{LOCAL_ARTIFACT_REGISTRY_PORT}":
        die(f"offline artifact ref {oci_ref!r} does not use the local e2e registry")

    repository = rest.rsplit(":", 1)[0]
    logs = capture([CONTAINER_ENGINE, "logs", LOCAL_ARTIFACT_REGISTRY_NAME])
    marker = f"GET /v2/{repository}/blobs/sha256:"
    if marker not in logs:
        die(f"local registry logs do not show offline artifact blob GETs for {repository}")

    log(f"Local registry served offline artifacts for {repository}")


def validate_additional_host_mounts_config(node_config: NodeConfig) -> None:
    """Verify AdditionalHostMounts are present in the persisted agent config and nspawn config."""
    if not node_config.additional_host_mounts:
        return

    log("Validating additional host mounts configuration...")

    # Check 1: the persisted agent config JSON must contain all configured mounts.
    # Double-encode with json.dumps so the inner script receives a Python string literal
    # that it can parse with json.loads(). Direct substitution would fail because
    # json.dumps() produces lowercase JSON booleans (true/false) which are not valid
    # Python literals.
    expected_mounts_json = json.dumps(
        [
            {
                "Source": m["source"],
                **({"Target": m["target"]} if m.get("target") else {}),
                **({"ReadOnly": True} if m.get("readOnly") else {}),
            }
            for m in node_config.additional_host_mounts
        ],
        sort_keys=True,
    )
    expected_mounts_literal = json.dumps(expected_mounts_json)
    ssh_cmd(f"""
sudo python3 - <<'PY'
import json
import pathlib
import sys

expected_mounts = json.loads({expected_mounts_literal})
paths = sorted(pathlib.Path("/tmp").glob("unbounded-agent-config.*.json"))
paths.append(pathlib.Path("/etc/unbounded/agent/config.json"))
for config_path in paths:
    if not config_path.exists():
        continue
    cfg = json.loads(config_path.read_text())
    mounts = cfg.get("AdditionalHostMounts") or []
    for want in expected_mounts:
        src = want["Source"]
        tgt = want.get("Target", src)
        ro = want.get("ReadOnly", False)
        found = any(
            m.get("Source") == src
            and m.get("Target", m.get("Source")) == tgt
            and bool(m.get("ReadOnly")) == ro
            for m in mounts
        )
        if not found:
            sys.exit(
                f"AdditionalHostMounts entry Source={{src!r}} Target={{tgt!r}} ReadOnly={{ro}} "
                f"not found in {{config_path}}: mounts={{mounts}}"
            )
    print(f"AdditionalHostMounts verified in {{config_path}}: {{len(expected_mounts)}} entries")
    sys.exit(0)
sys.exit("No agent config file with AdditionalHostMounts found")
PY
""")

    # Check 2: the nspawn config file must contain the correct Bind / BindReadOnly directives.
    log("Validating additional host mounts in nspawn config...")
    machine = active_nspawn_machine()
    nspawn_config_path = f"/etc/systemd/nspawn/{machine}.nspawn"
    nspawn_config = ssh_capture(f"sudo cat {nspawn_config_path}")

    for mount in node_config.additional_host_mounts:
        source = mount["source"]
        target = mount.get("target") or source
        read_only = bool(mount.get("readOnly"))
        directive = "BindReadOnly" if read_only else "Bind"
        expected_line = f"{directive}={source}:{target}"
        if expected_line not in nspawn_config:
            die(
                f"nspawn config {nspawn_config_path} missing expected directive "
                f"{expected_line!r}; full config:\n{nspawn_config}"
            )
        log(f"  found nspawn directive: {expected_line}")

    log("Additional host mounts configuration validated")


def validate_additional_host_devices_config(node_config: NodeConfig) -> None:
    """Verify AdditionalHostDevices are present in the persisted agent config and nspawn files."""
    if not node_config.additional_host_devices:
        return

    log("Validating additional host devices configuration...")

    # Check 1: the persisted agent config JSON must contain all configured devices.
    expected_devices_json = json.dumps(list(node_config.additional_host_devices))
    ssh_cmd(f"""
sudo python3 - <<'PY'
import json
import pathlib
import sys

expected_devices = {expected_devices_json}
paths = sorted(pathlib.Path("/tmp").glob("unbounded-agent-config.*.json"))
paths.append(pathlib.Path("/etc/unbounded/agent/config.json"))
for config_path in paths:
    if not config_path.exists():
        continue
    cfg = json.loads(config_path.read_text())
    devices = cfg.get("AdditionalHostDevices") or []
    for want in expected_devices:
        if want not in devices:
            sys.exit(
                f"AdditionalHostDevices entry {{want!r}} not found in {{config_path}}: "
                f"devices={{devices}}"
            )
    print(f"AdditionalHostDevices verified in {{config_path}}: {{len(expected_devices)}} entries")
    sys.exit(0)
sys.exit("No agent config file with AdditionalHostDevices found")
PY
""")

    # Check 2: for /dev/* entries, the nspawn config must have the Bind= directive and the
    # service override must have the DeviceAllow= directive.
    dev_paths = [d for d in node_config.additional_host_devices if d.startswith("/dev/")]
    if dev_paths:
        log("Validating additional host devices in nspawn config and service override...")
        machine = active_nspawn_machine()
        nspawn_config_path = f"/etc/systemd/nspawn/{machine}.nspawn"
        override_path = (
            f"/etc/systemd/system/systemd-nspawn@{machine}.service.d/override.conf"
        )
        nspawn_config = ssh_capture(f"sudo cat {nspawn_config_path}")
        service_override = ssh_capture(f"sudo cat {override_path}")

        for device in dev_paths:
            bind_line = f"Bind={device}"
            if bind_line not in nspawn_config:
                die(
                    f"nspawn config {nspawn_config_path} missing expected directive "
                    f"{bind_line!r}; full config:\n{nspawn_config}"
                )
            log(f"  found nspawn directive: {bind_line}")

            allow_line = f"DeviceAllow={device} rwm"
            if allow_line not in service_override:
                die(
                    f"service override {override_path} missing expected directive "
                    f"{allow_line!r}; full override:\n{service_override}"
                )
            log(f"  found service override directive: {allow_line}")

    log("Additional host devices configuration validated")


def wait_for_vm_host_reboot(previous_boot_id: str, timeout_secs: int = 300) -> None:
    """Wait for SSH to return with a different host boot ID."""

    log(f"Waiting for VM host to reboot (timeout: {timeout_secs}s)...")
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        result = subprocess.run(
            [
                "ssh", *SSH_OPTS, SSH_TARGET,
                "cat /proc/sys/kernel/random/boot_id",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        current_boot_id = result.stdout.strip() if result.returncode == 0 else ""
        if current_boot_id and current_boot_id != previous_boot_id:
            log(f"VM host boot ID changed: {previous_boot_id} -> {current_boot_id}")
            return
        time.sleep(3)

    die("timed out waiting for VM host reboot")


def wait_for_nspawn_machine(machine: str, timeout_secs: int = 300) -> None:
    """Wait for the named nspawn machine to become active after host reboot."""

    log(f"Waiting for nspawn machine '{machine}' to become active...")
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        result = ssh_capture_quiet(f"sudo machinectl show {machine}")
        if result.returncode == 0:
            log(f"nspawn machine '{machine}' is active")
            return
        time.sleep(3)

    die(f"timed out waiting for nspawn machine '{machine}' after host reboot")


def wait_for_machine_shell_success(
    machine: str,
    command: str,
    description: str,
    timeout_secs: int = 180,
    interval_secs: int = 3,
) -> None:
    """Poll *command* inside *machine* until it succeeds or the deadline passes."""

    log(f"Waiting until {description} (timeout: {timeout_secs}s)...")
    deadline = time.monotonic() + timeout_secs
    attempt = 0
    last_error = ""
    while True:
        attempt += 1
        result = machine_shell_quiet(machine, command)
        if result.returncode == 0:
            log(f"Confirmed {description} after {attempt} attempt(s)")
            return
        last_error = (
            f"exit {result.returncode}; stdout={result.stdout.strip()!r}; "
            f"stderr={result.stderr.strip()!r}"
        )
        log(f"  attempt {attempt}: {description} not yet true ({last_error})")
        if time.monotonic() >= deadline:
            break
        time.sleep(interval_secs)

    die(
        f"timed out after {timeout_secs}s and {attempt} attempt(s) waiting until "
        f"{description} in nspawn machine '{machine}'; last error: {last_error}"
    )


def validate_device_refresh_after_host_reboot() -> None:
    """Verify a device appearing during host boot is visible inside nspawn."""

    machine = active_nspawn_machine()
    nspawn_config_path = f"/etc/systemd/nspawn/{machine}.nspawn"
    override_path = (
        f"/etc/systemd/system/systemd-nspawn@{machine}.service.d/override.conf"
    )

    log("Validating device discovery refresh after a VM host reboot...")
    ssh_cmd(
        f"sudo test ! -e {DEVICE_REFRESH_PATH} && "
        f"! sudo grep -Fq {DEVICE_REFRESH_PATH} {nspawn_config_path} && "
        f"! sudo grep -Fq {DEVICE_REFRESH_PATH} {override_path}"
    )

    # Create an alias of /dev/zero on the next boot. Placing it under
    # /dev/infiniband makes it part of normal host device discovery without
    # requiring RDMA hardware in the e2e VM.
    ssh_cmd(f"""
sudo tee {DEVICE_REFRESH_TMPFILES_PATH} >/dev/null <<'EOF'
d /dev/infiniband 0755 root root -
c {DEVICE_REFRESH_PATH} 0666 root root - 1:5
EOF
""")

    previous_boot_id = ssh_capture("cat /proc/sys/kernel/random/boot_id").strip()
    if not previous_boot_id:
        die("VM host boot ID was empty before reboot")

    # SSH normally exits with 255 when systemd tears down the connection.
    subprocess.run(
        ["ssh", *SSH_OPTS, SSH_TARGET, "sudo systemctl reboot"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )

    wait_for_vm_host_reboot(previous_boot_id)
    wait_for_nspawn_machine(machine)
    wait_for_node_ready(AGENT_MACHINE_NAME)

    ssh_cmd(f"sudo test -c {DEVICE_REFRESH_PATH}")
    nspawn_config = ssh_capture(f"sudo cat {nspawn_config_path}")
    expected_bind = "Bind=/dev/infiniband:/dev/infiniband"
    if expected_bind not in nspawn_config:
        die(
            f"nspawn config {nspawn_config_path} missing refreshed directive "
            f"{expected_bind!r}; full config:\n{nspawn_config}"
        )

    service_override = ssh_capture(f"sudo cat {override_path}")
    expected_allow = "DeviceAllow=char-infiniband_verbs rwm"
    if expected_allow not in service_override:
        die(
            f"service override {override_path} missing refreshed directive "
            f"{expected_allow!r}; full override:\n{service_override}"
        )

    loaded_device_allow = ssh_capture(
        f"sudo systemctl show systemd-nspawn@{machine}.service "
        "--property=DeviceAllow"
    )
    if "char-infiniband_verbs" not in loaded_device_allow:
        die(
            "systemd did not load the refreshed DeviceAllow setting; "
            f"loaded property: {loaded_device_allow!r}"
        )

    # The manager property verifies the service-level permission was reloaded;
    # the in-container check verifies the refreshed directory bind exposes the
    # device. The synthetic /dev/zero alias is not an RDMA device class.
    # `machinectl show` succeeds as soon as nspawn registers the machine, and
    # the node's Ready condition can still be the stale pre-reboot value, so
    # the container's init may not accept commands from the host yet. Poll the
    # in-container check instead of running it once.
    wait_for_machine_shell_success(
        machine,
        f"test -c {DEVICE_REFRESH_PATH}",
        "refreshed device is visible inside nspawn",
    )

    log("Device discovery refresh after VM host reboot validated")


def _run_scenario_command(command: str, node_config: NodeConfig, env: dict[str, str]) -> None:
    args = [sys.executable, str(Path(__file__))]
    if VERBOSE:
        args.append("--verbose")
    if node_config.path:
        args.extend(["--node-config", node_config.path])
    if node_config.offline_artifacts_oci_ref:
        args.extend(["--offline-artifacts-oci-ref", node_config.offline_artifacts_oci_ref])
    if node_config.rootfs_oci_image:
        args.extend(["--offline-rootfs-oci-image", node_config.rootfs_oci_image])
    args.append(command)

    child_env = {**os.environ, **env}
    log(f"Scenario {node_config.name}: starting {command}")
    process = subprocess.Popen(args, env=child_env, start_new_session=True)
    try:
        code = process.wait(timeout=1500)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, 15)
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, 9)
            process.wait()
        raise TimeoutError(f"scenario {node_config.name}: {command} exceeded 1500s") from None
    if code:
        raise subprocess.CalledProcessError(code, args)
    log(f"Scenario {node_config.name}: completed {command}")


def _validate_node_config_scenario(node_config: NodeConfig, index: int, agent_url: str) -> None:
    name = node_config.name
    env = scenario_env(node_config, index)
    env["AGENT_URL"] = agent_url
    directory = Path(env["VM_DIR"])
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "retired").unlink(missing_ok=True)

    log(f"Starting agent config scenario {name!r} on {env['VM_NAME']} ({env['VM_IP']})")
    _run_scenario_command("launch-vm", node_config, env)
    if node_config.block_external_network:
        _run_scenario_command("prepare-blocked-network-vm", node_config, env)
        _run_scenario_command("block-external-network", node_config, env)

    _run_scenario_command("run-agent", node_config, env)

    wait_command = "wait-for-node"
    for command in (
        wait_command,
        "validate-node-config",
        "dump-persisted-agent-config",
        "validate-machine-cr-created",
    ):
        _run_scenario_command(command, node_config, env)

    if node_config.validate_device_refresh_after_host_reboot:
        _run_scenario_command(
            "validate-device-refresh-after-host-reboot", node_config, env,
        )

    if node_config.local_dns:
        _run_scenario_command("validate-node-reboot-operation", node_config, env)
        _run_scenario_command("validate-node-config", node_config, env)

    _run_scenario_command("validate-workload", node_config, env)
    _run_scenario_command("validate-node-repave-upgrade", node_config, env)
    _run_scenario_command("validate-kube-proxy", node_config, env)
    if node_config.local_dns:
        _run_scenario_command("validate-node-config", node_config, env)
        _run_scenario_command("reset-agent", node_config, env)
        cleanup_check = (
            "test ! -e /sys/class/net/localdns && "
            "! sudo nft list table ip unbounded_localdns >/dev/null 2>&1"
        )
        deadline = time.monotonic() + 60
        scenario_key = Path(env["VM_DIR"]) / "ssh" / "id_ed25519"
        scenario_target = f"{VM_SSH_USER}@{env['VM_IP']}"
        while True:
            result = subprocess.run(
                [
                    "ssh",
                    "-o", "StrictHostKeyChecking=no",
                    "-o", "UserKnownHostsFile=/dev/null",
                    "-o", "ConnectTimeout=10",
                    "-i", str(scenario_key),
                    scenario_target,
                    cleanup_check,
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            if result.returncode == 0:
                break
            if time.monotonic() >= deadline:
                die(
                    "LocalDNS host state remained after reset: "
                    f"rc={result.returncode}, stderr={result.stderr.strip()}"
                )
            time.sleep(2)

    retire_config_scenario(node_config, env)
    log(f"Agent config scenario {name!r} passed")


def retire_config_scenario(node_config: NodeConfig, env: dict[str, str]) -> None:
    logs_dir = LOGS_DIR
    logs_dir.mkdir(parents=True, exist_ok=True)
    directory = Path(env["VM_DIR"])
    _collect_one_vm_logs(logs_dir, env["VM_NAME"], env["VM_IP"], directory, f"{_safe_name(node_config.name)}-")
    _stop_qemu_by_pid_file(directory / f"{env['VM_NAME']}.pid", env["VM_NAME"])
    (directory / "retired").touch()
    kubectl(["delete", "node", env["AGENT_MACHINE_NAME"], "--ignore-not-found", "--wait=false"], timeout=30)


def patch_kind_control_plane_node_ip() -> None:
    """Advertise the Kind control plane IP reachable from e2e VMs."""
    patch = [
        {
            "op": "replace",
            "path": "/status/addresses",
            "value": [
                {"type": "InternalIP", "address": f"{VM_SUBNET}.2"},
                {"type": "Hostname", "address": KIND_CONTAINER},
            ],
        },
    ]
    run_quiet([
        KUBECTL, "patch", "node", KIND_CONTAINER,
        "--subresource", "status",
        "--type", "json",
        "-p", json.dumps(patch),
    ], check=False)


def validate_node_config_scenarios() -> None:
    """Discover node config scenarios and validate them in parallel."""
    # Refused before any mirroring or VM work; see the same check in run_agent.
    if host_image().provisioning == "ignition":
        die("the configuration suite is not supported with Ignition; run E2E_SUITE=lifecycle")
    workers = int(os.environ.get("CONFIG_SCENARIO_WORKERS", "2"))
    if workers < 1:
        die("CONFIG_SCENARIO_WORKERS must be positive")
    patch_kind_control_plane_node_ip()
    configs = mirror_oci_refs_to_local_registry(discover_node_configs())
    agent_url = prepare_agent_artifacts()

    log(f"Starting HTTP file server on {VM_GATEWAY}:{SERVE_PORT}...")
    handler = _make_handler(str(VM_DIR))
    httpd = HTTPServer((VM_GATEWAY, SERVE_PORT), handler)
    server_thread = Thread(target=httpd.serve_forever, daemon=True)
    server_thread.start()
    log(f"Agent download URL: {agent_url}")

    failures: list[str] = []
    (VM_DIR / "node-config-scenarios").touch()

    def record_failure(name: str, exc: Exception) -> None:
        if isinstance(exc, subprocess.CalledProcessError):
            failures.append(f"{name}: {exc.cmd} exited with {exc.returncode}")
        else:
            failures.append(f"{name}: {exc}")

    def run_parallel(scenarios: list[tuple[int, NodeConfig]]) -> None:
        if not scenarios:
            return

        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as executor:
            futures = {
                executor.submit(_validate_node_config_scenario, cfg, index, agent_url): cfg.name
                for index, cfg in scenarios
            }
            for future in concurrent.futures.as_completed(futures):
                name = futures[future]
                try:
                    future.result()
                except Exception as exc:
                    record_failure(name, exc)

    try:
        indexed_configs = list(enumerate(configs))
        online = [(index, cfg) for index, cfg in indexed_configs if not cfg.block_external_network]
        for start in range(0, len(online), workers):
            run_parallel(online[start:start + workers])
            if failures:
                break
        if not failures:
            for index, cfg in indexed_configs:
                if not cfg.block_external_network:
                    continue
                try:
                    _validate_node_config_scenario(cfg, index, agent_url)
                except Exception as exc:
                    record_failure(cfg.name, exc)
    finally:
        httpd.shutdown()

    if failures:
        die("agent config scenario validation failed: " + "; ".join(failures))

    validate_kube_proxy()


# ---------------------------------------------------------------------------
# dump-persisted-agent-config
# ---------------------------------------------------------------------------
def dump_persisted_agent_config() -> None:
    """Print persisted agent config files from the VM with sensitive values redacted."""

    log("Dumping persisted agent config from VM...")
    ssh_cmd(r"""
set -euo pipefail
sudo python3 - <<'PY'
import json
import pathlib

CONFIG_DIR = pathlib.Path("/etc/unbounded/agent")
# Sensitive key names are compared in lowercase.
SENSITIVE_KEYS = {"bootstraptoken"}


def redact(value):
    if isinstance(value, dict):
        return {
            key: "<redacted>" if key.lower() in SENSITIVE_KEYS else redact(item)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [redact(item) for item in value]
    return value


paths = [CONFIG_DIR / "config.json"]
paths.extend(sorted(CONFIG_DIR.glob("*-applied-config.json")))

seen = set()
for path in paths:
    if path in seen or not path.exists():
        continue
    seen.add(path)
    print(f"===== {path} =====")
    try:
        data = json.loads(path.read_text())
        print(json.dumps(redact(data), indent=2, sort_keys=True))
    except Exception as exc:
        print(f"<failed to read JSON: {exc}>")

for path in sorted(CONFIG_DIR.glob("*.sha256")):
    print(f"===== {path} =====")
    try:
        print(path.read_text().strip())
    except Exception as exc:
        print(f"<failed to read checksum: {exc}>")
PY
""")


# ---------------------------------------------------------------------------
# Network diagnostics (non-fatal)
# ---------------------------------------------------------------------------
def _run_diag(label: str, args: list[str]) -> None:
    """Run a single diagnostic command, printing its output under *label*.

    Only produces output when ``--verbose`` is active.
    """
    if not VERBOSE:
        return
    diag(label)
    result = subprocess.run(args, capture_output=True, text=True, check=False)
    out = (result.stdout or "").rstrip()
    err = (result.stderr or "").rstrip()
    if out:
        for line in out.splitlines():
            print(f"  {line}", flush=True)
    if err:
        for line in err.splitlines():
            print(f"  (stderr) {line}", flush=True)
    if result.returncode != 0:
        print(f"  (exit code {result.returncode})", flush=True)


def _log_network_diagnostics() -> None:
    """Emit non-fatal network diagnostics from the VM, Kind container, and host.

    Only produces output when ``--verbose`` is active.  Called in
    validate_workload() after the pod reaches Running but before we attempt
    ``kubectl logs`` (which proxies through the kubelet and may fail with
    "no route to host" if there is a networking issue between the Kind
    container and the VM).
    """
    if not VERBOSE:
        return
    log("=== Network diagnostics (non-fatal) ===")

    # -- From the VM (via SSH) --
    _run_diag("VM: nft list ruleset",
              ["ssh", *SSH_OPTS, SSH_TARGET, "sudo", "nft", "list", "ruleset"])
    # Show ALL listening TCP sockets (unfiltered) so we can see what port
    # the kubelet is actually on.  sudo is needed to see process names for
    # sockets owned by nspawn processes.
    _run_diag("VM: sudo ss -tlnp (all listening)",
              ["ssh", *SSH_OPTS, SSH_TARGET, "sudo", "ss", "-tlnp"])
    _run_diag("VM: ip addr show",
              ["ssh", *SSH_OPTS, SSH_TARGET, "ip", "addr", "show"])

    # -- From the Kind container --
    _run_diag("Kind: ip addr show eth-e2e",
              ["docker", "exec", KIND_CONTAINER, "ip", "addr", "show", "eth-e2e"])
    _run_diag("Kind: ip route",
              ["docker", "exec", KIND_CONTAINER, "ip", "route"])
    _run_diag("Kind: ip neigh show",
              ["docker", "exec", KIND_CONTAINER, "ip", "neigh", "show"])
    _run_diag("Kind: ping VM",
              ["docker", "exec", KIND_CONTAINER,
               "ping", "-c", "2", "-W", "2", VM_IP])
    _run_diag("Kind: curl kubelet /healthz",
              ["docker", "exec", KIND_CONTAINER,
               "curl", "-sk", "--connect-timeout", "5",
               f"https://{VM_IP}:10250/healthz"])

    # -- From the host --
    # Show ALL interfaces so we can verify veth-kind-e2e exists and is UP.
    _run_diag("Host: ip link show (all)",
              ["ip", "link", "show"])
    _run_diag("Host: ip -d link show type veth",
              ["ip", "-d", "link", "show", "type", "veth"])
    _run_diag("Host: bridge link show",
              ["bridge", "link", "show"])

    log("=== End network diagnostics ===")


# ---------------------------------------------------------------------------
# validate-kube-proxy
# ---------------------------------------------------------------------------
def validate_kube_proxy() -> None:
    """Validate that kube-proxy pods are Running on every node in the cluster.

    kube-proxy requires /lib/modules from the host kernel to load kernel
    modules via modprobe. This check catches regressions where the nspawn
    container does not bind-mount /lib/modules.
    """

    timeout_secs = 180

    # Get all node names.
    node_names_raw = kubectl_capture(["get", "nodes", "-o", "jsonpath={.items[*].metadata.name}"])
    all_nodes = set(node_names_raw.split())
    if not all_nodes:
        die("No nodes found in the cluster")
    log(f"Cluster nodes: {sorted(all_nodes)}")

    # Wait for kube-proxy pods to be Running on every node.
    log(f"Waiting for kube-proxy pods to be Running on all {len(all_nodes)} node(s) "
        f"(timeout: {timeout_secs}s)...")
    elapsed = 0
    while elapsed < timeout_secs:
        result = subprocess.run(
            [KUBECTL, "get", "pods", "-n", "kube-system",
             "-l", "k8s-app=kube-proxy",
             "-o", "json"],
            capture_output=True, text=True,
        )
        if result.returncode != 0:
            if elapsed > 0 and elapsed % 30 == 0:
                log(f"  ({elapsed}s) Failed to list kube-proxy pods")
            time.sleep(5)
            elapsed += 5
            continue

        pods = json.loads(result.stdout).get("items", [])
        running_nodes: set[str] = set()
        for pod in pods:
            phase = pod.get("status", {}).get("phase", "")
            node = pod.get("spec", {}).get("nodeName", "")
            if phase == "Running" and node:
                running_nodes.add(node)

        if running_nodes >= all_nodes:
            log(f"kube-proxy Running on all nodes after {elapsed}s")
            break

        missing = sorted(all_nodes - running_nodes)
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) kube-proxy not yet Running on: {missing}")
        time.sleep(5)
        elapsed += 5
    else:
        log("kube-proxy pod status:")
        subprocess.run([KUBECTL, "get", "pods", "-n", "kube-system",
                        "-l", "k8s-app=kube-proxy", "-o", "wide"], check=False)
        # Show logs from non-Running pods for debugging.
        for pod in pods:
            phase = pod.get("status", {}).get("phase", "")
            name = pod.get("metadata", {}).get("name", "")
            if phase != "Running" and name:
                log(f"Logs for {name}:")
                subprocess.run([KUBECTL, "logs", name, "-n", "kube-system",
                                "--tail=50"], check=False)
        die(f"kube-proxy not Running on all nodes after {timeout_secs}s. "
            f"Missing: {sorted(all_nodes - running_nodes)}")

    log("============================================")
    log("  kube-proxy validation PASSED")
    log("============================================")
    kubectl(["get", "pods", "-n", "kube-system", "-l", "k8s-app=kube-proxy", "-o", "wide"])


# ---------------------------------------------------------------------------
# validate-workload
# ---------------------------------------------------------------------------
def validate_workload() -> None:
    """Deploy test pods on the agent node and verify they run."""

    timeout_secs = 300
    pod_suffix = _safe_name(AGENT_MACHINE_NAME)
    hello_pod_name = f"e2e-hello-{pod_suffix}"
    dns_pod_name = f"e2e-dns-test-{pod_suffix}"

    # Create test namespace (idempotent)
    log(f"Creating test namespace '{TEST_NS}'...")
    ns_yaml = capture([KUBECTL, "create", "namespace", TEST_NS,
                       "--dry-run=client", "-o", "yaml"])
    kubectl(["apply", "-f", "-"], input=ns_yaml.encode())

    # Clean up any stale pods from a previous run (e.g. after reset + rejoin)
    for pod_name in (hello_pod_name, dns_pod_name):
        run_quiet([KUBECTL, "delete", "pod", pod_name, "-n", TEST_NS,
                   "--ignore-not-found"], check=False)

    # Deploy hello pod
    log(f"Deploying test pod on node '{AGENT_MACHINE_NAME}'...")
    hello_pod = {
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": hello_pod_name, "namespace": TEST_NS, "labels": {"app": "e2e-hello"}},
        "spec": {
            "nodeName": AGENT_MACHINE_NAME,
            "containers": [{
                "name": "hello",
                "image": E2E_WORKLOAD_IMAGE,
                "command": ["sh", "-c", "echo 'Hello from unbounded agent node!' && sleep 3600"],
            }],
            "restartPolicy": "Never",
            "tolerations": [{"operator": "Exists"}],
        },
    }
    kubectl(["apply", "-f", "-"], input=json.dumps(hello_pod).encode())

    # Wait for Running
    log(f"Waiting for pod '{hello_pod_name}' to be Running...")
    elapsed = 0
    while elapsed < timeout_secs:
        result = subprocess.run(
            [KUBECTL, "get", "pod", hello_pod_name, "-n", TEST_NS,
             "-o", "jsonpath={.status.phase}"],
            capture_output=True, text=True,
        )
        phase = result.stdout.strip() if result.returncode == 0 else ""
        if phase == "Running":
            log(f"Pod '{hello_pod_name}' is Running after {elapsed}s")
            break
        if phase in ("Failed", "Unknown"):
            subprocess.run([KUBECTL, "describe", "pod", hello_pod_name, "-n", TEST_NS], check=False)
            die(f"Pod '{hello_pod_name}' entered {phase} state")
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) Pod phase: {phase or 'Pending'}")
        time.sleep(5)
        elapsed += 5
    else:
        subprocess.run([KUBECTL, "describe", "pod", hello_pod_name, "-n", TEST_NS], check=False)
        die(f"Timed out waiting for pod '{hello_pod_name}' to be Running after {timeout_secs}s")

    # Emit network diagnostics before attempting kubectl logs.  The API
    # server proxies log requests through the kubelet (port 10250) on the
    # agent node.  If the Kind container cannot reach the VM this will fail
    # with "no route to host".  The diagnostics help pinpoint the cause.
    _log_network_diagnostics()

    # Check logs (retry; kubectl logs can fail transiently right after a pod
    # starts because the API server proxies to the kubelet which may not have
    # the log stream ready yet).
    log("Checking pod logs...")
    logs = ""
    log_attempts = 6
    for attempt in range(1, log_attempts + 1):
        result = subprocess.run(
            [KUBECTL, "logs", hello_pod_name, "-n", TEST_NS],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            logs = result.stdout.strip()
            break
        if attempt < log_attempts:
            log(f"  kubectl logs failed (attempt {attempt}/{log_attempts}): {result.stderr.strip()}")
            time.sleep(5)
        else:
            log(f"  kubectl logs failed (attempt {attempt}/{log_attempts}): {result.stderr.strip()}")
            subprocess.run([KUBECTL, "describe", "pod", hello_pod_name, "-n", TEST_NS], check=False)
            die(f"kubectl logs failed after {log_attempts} attempts")

    print(logs, flush=True)
    if "Hello from unbounded agent node!" not in logs:
        die("Pod logs do not contain expected message")
    log("Pod logs contain expected message")

    # Verify node placement
    pod_node = kubectl_capture(["get", "pod", hello_pod_name, "-n", TEST_NS,
                                 "-o", "jsonpath={.spec.nodeName}"])
    if pod_node != AGENT_MACHINE_NAME:
        die(f"Pod is running on '{pod_node}' instead of '{AGENT_MACHINE_NAME}'")
    log(f"Pod is running on the correct node: {pod_node}")

    # DNS convergence is bounded; persistent failure is fatal.
    log("Deploying DNS test pod on agent node...")
    dns_pod = {
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": dns_pod_name, "namespace": TEST_NS, "labels": {"app": "e2e-dns-test"}},
        "spec": {
            "nodeName": AGENT_MACHINE_NAME,
            "containers": [{
                "name": "dns",
                "image": E2E_WORKLOAD_IMAGE,
                "command": ["sh", "-c", "".join([
                    "for attempt in 1 2 3 4 5 6; do ",
                    "if nslookup kubernetes.default.svc.cluster.local; then echo DNS_OK; exit 0; fi; ",
                    "sleep 5; done; exit 1",
                ])],
            }],
            "restartPolicy": "Never",
            "tolerations": [{"operator": "Exists"}],
        },
    }
    kubectl(["apply", "-f", "-"], input=json.dumps(dns_pod).encode())

    log("Waiting for DNS test pod to complete...")
    dns_passed = False
    elapsed = 0
    while elapsed < timeout_secs:
        result = subprocess.run(
            [KUBECTL, "get", "pod", dns_pod_name, "-n", TEST_NS,
             "-o", "jsonpath={.status.phase}"],
            capture_output=True, text=True,
        )
        phase = result.stdout.strip() if result.returncode == 0 else ""
        if phase == "Succeeded":
            log(f"DNS test pod completed successfully after {elapsed}s")
            dns_passed = True
            break
        if phase == "Failed":
            log("DNS test pod failed")
            break
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) DNS test pod phase: {phase or 'Pending'}")
        time.sleep(5)
        elapsed += 5

    dns_result = subprocess.run(
        [KUBECTL, "logs", dns_pod_name, "-n", TEST_NS],
        capture_output=True, text=True,
    )
    dns_logs = dns_result.stdout.strip() if dns_result.returncode == 0 else ""
    if dns_logs:
        print(dns_logs, flush=True)

    if dns_passed and "DNS_OK" in dns_logs:
        log("Cluster DNS resolution works from agent node")
    else:
        die("Cluster DNS resolution did not work from agent node")

    log("============================================")
    log("  Workload validation PASSED")
    log("============================================")
    kubectl(["get", "pods", "-n", TEST_NS, "-o", "wide"])


# ---------------------------------------------------------------------------
# reset-agent
# ---------------------------------------------------------------------------
def reset_agent() -> None:
    """Trigger AgentReset and verify the node is removed."""

    if not SSH_KEY.exists():
        die(f"SSH key not found: {SSH_KEY}. Run create-vm first.")

    operation_name = f"e2e-agent-reset-{int(time.time())}"

    run_quiet([KUBECTL, "delete", _machine_operation_resource(), operation_name,
               "--ignore-not-found"], check=False)

    create_machine_operation(operation_name, AGENT_MACHINE_NAME, "AgentReset")

    operation = wait_for_machine_operation_complete(operation_name, timeout_secs=300)
    status = operation.get("status", {})
    if status.get("message") != "AgentReset completed":
        die(f"unexpected MachineOperation message: {status.get('message')!r}")

    log("AgentReset MachineOperation completed")

    # Verify the node is removed from the cluster
    node_timeout = int(os.environ.get("NODE_TIMEOUT", "120"))
    log(f"Waiting for node '{AGENT_MACHINE_NAME}' to be removed (timeout: {node_timeout}s)...")

    # Delete the node object from the cluster (reset only cleans up the host,
    # the node object must be removed separately).
    run_quiet([KUBECTL, "delete", "node", AGENT_MACHINE_NAME, "--ignore-not-found"], check=False)

    elapsed = 0
    while elapsed < node_timeout:
        ret = subprocess.run(
            [KUBECTL, "get", "node", AGENT_MACHINE_NAME, "-o", "name"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        if ret.returncode != 0:
            log(f"Node '{AGENT_MACHINE_NAME}' removed after {elapsed}s")
            break
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) Node still present...")
        time.sleep(5)
        elapsed += 5
    else:
        die(f"Timed out waiting for node '{AGENT_MACHINE_NAME}' to be removed after {node_timeout}s")

    # Verify the node stack of the mode under test is gone from the VM.
    validate_node_stack_removed()

    validate_reset_cleanup()

    log("============================================")
    log("  Agent reset PASSED")
    log("============================================")


def agent_files(root: str) -> list[str]:
    """Return the agent's own files under *root*, the host root or the legacy root."""
    names = ["unbounded-agent", "unbounded-agent-blue", "unbounded-agent-green", "unbounded-agent-current",
             "unbounded-agent-last-good", "unbounded-agent-nspawn-lifecycle", "unbounded-agent-daemon-recovery.sh"]
    return [f"{root}/bin/{name}" for name in names] + [f"{root}/libexec/unbounded-localdns-network"]


def present_on_host(paths: list[str]) -> list[str]:
    """Return which of *paths* exist on the VM. A dangling link counts: -e
    follows it, but it is still a file something left behind."""
    checks = " ; ".join(f'if [ -e "{path}" ] || [ -L "{path}" ]; then echo "{path}"; fi' for path in paths)
    return ssh_capture(f"sudo sh -c '{checks}'").split()


def validate_reset_cleanup() -> None:
    """Assert reset removed the agent's files under both roots, and the host root
    itself, since reset does not depend on the host having been migrated. A
    leftover such as the recovery script makes the next bootstrap's preflight
    refuse a host the operator was just told is clean."""
    log(f"Verifying reset removed the agent's files under {HOST_ROOT} and {LEGACY_HOST_ROOT}...")

    must_be_absent = [
        HOST_ROOT, HOST_ROOT_STAGING, *agent_files(HOST_ROOT), *agent_files(LEGACY_HOST_ROOT),
        "/etc/systemd/system/unbounded-agent-daemon.service",
        "/etc/systemd/system/multi-user.target.wants/unbounded-agent-daemon.service",
        "/etc/systemd/system/unbounded-agent-daemon-recovery.service",
        "/etc/unbounded/agent",
        # Ownership left behind would admit the next start as a resumed or
        # completed installation on a host that has neither.
        "/var/lib/unbounded/agent/install-state.json",
    ]
    # A first-boot unit that survived, or its enablement, would bootstrap the
    # host again on the next boot.
    if host_image().provisioning == "ignition":
        must_be_absent += [f"/etc/systemd/system/{IGNITION_BOOTSTRAP_UNIT}",
                           f"/etc/systemd/system/multi-user.target.wants/{IGNITION_BOOTSTRAP_UNIT}"]

    remaining = present_on_host(must_be_absent)
    if remaining:
        for path in remaining:
            log(f"  still present: {path}")
        die(f"reset left {len(remaining)} agent artifacts on the host")

    log(f"Reset removed all {len(must_be_absent)} agent artifacts")


# ---------------------------------------------------------------------------
# install-machine-crd
# ---------------------------------------------------------------------------
def install_machine_crd() -> None:
    """Install Machine-related CRDs and bootstrapper RBAC."""

    crd_paths = [
        REPO_ROOT / "deploy" / "machina" / "crd" / "unbounded-cloud.io_machines.yaml",
        REPO_ROOT / "deploy" / "machina" / "crd" / "unbounded-cloud.io_machineoperations.yaml",
        REPO_ROOT / "deploy" / "machina" / "crd" / "unbounded-cloud.io_machineconfigurations.yaml",
        REPO_ROOT / "deploy" / "machina" / "crd" / "unbounded-cloud.io_machineconfigurationversions.yaml",
    ]
    rbac_path = REPO_ROOT / "deploy" / "machina" / "rendered" / "07-bootstrapper-rbac.yaml"

    for crd_path in crd_paths:
        if not crd_path.exists():
            die(f"Machina CRD not found: {crd_path}")

    log("Rendering machina manifests...")
    run(["make", "machina-manifests"], cwd=str(REPO_ROOT))

    if not rbac_path.exists():
        die(f"Bootstrapper RBAC not found after render: {rbac_path}")

    log("Installing Machine-related CRDs...")
    for crd_path in crd_paths:
        kubectl(["apply", "-f", str(crd_path)])

    log("Installing bootstrapper RBAC...")
    kubectl(["apply", "-f", str(rbac_path)])

    log("Machine CRDs and RBAC installed")


# ---------------------------------------------------------------------------
# deploy-unbounded-net-controller
# ---------------------------------------------------------------------------
def deploy_unbounded_net_controller() -> None:
    """Build and deploy the unbounded-net controller into the Kind cluster."""

    log("Building unbounded-net controller...")
    run(["make", "unbounded-net-controller-build"], cwd=str(REPO_ROOT))
    build_e2e_controller_image(
        NET_CONTROLLER_E2E_IMAGE,
        REPO_ROOT / "bin" / "unbounded-net-controller",
        "unbounded-net-controller",
    )
    load_image_into_kind(NET_CONTROLLER_E2E_IMAGE)

    api_server = kind_api_server_url()
    log("Rendering unbounded-net manifests...")
    run([
        "make", "net-manifests",
        f"NET_CONTROLLER_IMAGE={NET_CONTROLLER_E2E_IMAGE}",
        "NET_NODE_IMAGE=unbounded-net-node:agent-e2e-unused",
        f"NET_APISERVER_URL={api_server}",
    ], cwd=str(REPO_ROOT))

    rendered = REPO_ROOT / "deploy" / "net" / "rendered"
    controller = rendered / "controller"
    set_manifest_image_pull_policy(controller / "03-deployment.yaml", "IfNotPresent")
    log("Installing unbounded-net CRDs and controller manifests...")
    for crd_path in sorted((rendered / "crd").glob("*.yaml")):
        apply_manifest(crd_path)
    for manifest_path in sorted(rendered.glob("*.yaml")) + sorted(controller.glob("*.yaml")):
        apply_manifest(manifest_path)

    try:
        wait_for_rollout(UNBOUNDED_NS, "deployment/unbounded-net-controller")
    except subprocess.CalledProcessError:
        print_controller_logs(UNBOUNDED_NS, "app.kubernetes.io/name=unbounded-net-controller")
        die("unbounded-net controller rollout failed")

    log("unbounded-net controller deployed")


# ---------------------------------------------------------------------------
# start-machina-controller
# ---------------------------------------------------------------------------
def start_machina_controller() -> None:
    """Build and deploy the machina controller into the Kind cluster."""

    log("Building machina controller...")
    run(["make", "machina-build"], cwd=str(REPO_ROOT))
    build_e2e_controller_image(MACHINA_E2E_IMAGE, REPO_ROOT / "bin" / "machina", "machina")
    load_image_into_kind(MACHINA_E2E_IMAGE)

    api_server = kind_api_server_url()
    log("Rendering machina manifests...")
    run([
        "make", "machina-manifests",
        f"MACHINA_IMAGE={MACHINA_E2E_IMAGE}",
        f"MACHINA_API_SERVER_ENDPOINT={api_server}",
        # machina's own experimental gate is covered by its unit tests. The
        # suites test the agent's gate, so machina must not mask the agent's
        # reports with ExperimentalModeDisabled when a suite declares container.
        "MACHINA_EXPERIMENTAL_CONTAINER_ISOLATION=true",
    ], cwd=str(REPO_ROOT))

    rendered = REPO_ROOT / "deploy" / "machina" / "rendered"
    set_manifest_image_pull_policy(rendered / "04-deployment.yaml", "IfNotPresent")
    log("Installing machina controller manifests...")
    for manifest_path in [
        rendered / "01-namespace.yaml",
        rendered / "03-config.yaml",
        rendered / "02-rbac.yaml",
        rendered / "05-service.yaml",
        rendered / "04-deployment.yaml",
    ]:
        apply_manifest(manifest_path)

    try:
        wait_for_rollout(UNBOUNDED_NS, "deployment/machina-controller")
    except subprocess.CalledProcessError:
        print_controller_logs(UNBOUNDED_NS, "app=machina-controller")
        die("machina controller rollout failed")

    log("Machina controller deployed")


# ---------------------------------------------------------------------------
# validate-controllers-healthy
# ---------------------------------------------------------------------------
def validate_controllers_healthy() -> None:
    """Verify e2e controllers are not crashing or repeating error logs."""

    _validate_controller_health(
        "unbounded-net",
        UNBOUNDED_NS,
        "app.kubernetes.io/name=unbounded-net-controller",
    )
    _validate_controller_health("machina", UNBOUNDED_NS, "app=machina-controller")

    log("Controllers are healthy")


# ---------------------------------------------------------------------------
# validate-machina-controller
# ---------------------------------------------------------------------------
def mcv_name(config_name: str, version: int) -> str:
    """Return the canonical MachineConfigurationVersion name."""

    return f"{config_name}-v{version}"


def validate_machina_controller() -> None:
    """Verify the machina controller reconciles MachineConfiguration objects."""

    name = MACHINE_CONFIG_NAME

    def wait_for_mcv(
        mcv_name: str,
        expected_version: int,
        expected_node_labels: dict[str, str] | None,
    ) -> dict[str, Any]:
        timeout_secs = 60
        elapsed = 0
        while elapsed < timeout_secs:
            result = subprocess.run(
                [KUBECTL, "get", "machineconfigurationversion", mcv_name, "-o", "json"],
                capture_output=True, text=True,
            )
            if result.returncode == 0:
                mcv = json.loads(result.stdout)
                version = mcv.get("spec", {}).get("version")
                config = mcv.get("metadata", {}).get("labels", {}).get(
                    "unbounded-cloud.io/machine-configuration",
                )
                node_labels = mcv.get("spec", {}).get("template", {}).get(
                    "kubernetes", {},
                ).get("nodeLabels")
                if (
                    version == expected_version
                    and config == name
                    and node_labels == expected_node_labels
                ):
                    return mcv

            if elapsed > 0 and elapsed % 15 == 0:
                log(f"  ({elapsed}s) waiting for MachineConfigurationVersion '{mcv_name}'...")
            time.sleep(5)
            elapsed += 5

        print_controller_logs(UNBOUNDED_NS, "app=machina-controller")
        die(f"MachineConfigurationVersion '{mcv_name}' was not ready after {timeout_secs}s")

    log(f"Validating machina controller with MachineConfiguration '{name}'...")
    version_json = json.loads(kubectl_capture(["version", "-o", "json"]))
    server_version = version_json.get("serverVersion", {}).get("gitVersion")
    if not server_version:
        die(f"Could not resolve server version from kubectl version: {version_json}")

    manifest = {
        "apiVersion": "unbounded-cloud.io/v1alpha3",
        "kind": "MachineConfiguration",
        "metadata": {
            "name": name,
            "labels": {"e2e.unbounded-cloud.io/test": "agent-kind"},
        },
        "spec": {
            "template": {
                "kubernetes": {
                    "version": server_version,
                },
            },
        },
    }
    kubectl(["apply", "-f", "-"], input=json.dumps(manifest).encode())

    v1_name = mcv_name(name, 1)
    v1 = wait_for_mcv(v1_name, 1, None)
    log(f"MachineConfigurationVersion '{v1_name}' created")

    kubectl([
        "patch", "machineconfigurationversion", v1_name,
        "--subresource=status", "--type=merge",
        "-p", json.dumps({
            "status": {
                "deployed": True,
                "deployedMachines": 1,
            },
        }),
    ])

    updated_node_labels = {"e2e.unbounded-cloud.io/config-version": "v2"}
    manifest["spec"]["template"]["kubernetes"]["nodeLabels"] = updated_node_labels
    kubectl(["apply", "-f", "-"], input=json.dumps(manifest).encode())

    v2_name = mcv_name(name, 2)
    wait_for_mcv(v2_name, 2, updated_node_labels)
    log(f"MachineConfigurationVersion '{v2_name}' created after config change")

    v1 = json.loads(kubectl_capture([
        "get", "machineconfigurationversion", v1_name, "-o", "json",
    ]))
    v1_node_labels = v1.get("spec", {}).get("template", {}).get(
        "kubernetes", {},
    ).get("nodeLabels")
    if v1_node_labels is not None:
        die(f"MachineConfigurationVersion '{v1_name}' changed unexpectedly: {v1_node_labels}")


# ---------------------------------------------------------------------------
# delete-machine-cr
# ---------------------------------------------------------------------------
def delete_machine_cr() -> None:
    """Delete the Machine CR (idempotent)."""

    log(f"Deleting Machine CR '{AGENT_MACHINE_NAME}'...")
    run_quiet([KUBECTL, "delete", "machine", AGENT_MACHINE_NAME,
               "--ignore-not-found"], check=False)
    log(f"Machine CR '{AGENT_MACHINE_NAME}' deleted")


# ---------------------------------------------------------------------------
# validate-machine-cr-created
# ---------------------------------------------------------------------------
def validate_machine_cr_created(node_config: NodeConfig) -> None:
    """Validate the agent self-registered a Machine CR during bootstrap.

    The daemon registers the Machine CR at startup, so this function polls
    until the CR appears (with a timeout). Once found, it asserts the CR
    does NOT have the pre-created marker annotation and has the correct
    ``bootstrapTokenRef`` derived from the bootstrap token created by
    run-agent.
    """

    token_id_file = VM_DIR / "token-id"
    if not token_id_file.exists():
        die(f"Token ID file not found: {token_id_file}. Run run-agent first.")
    token_id = token_id_file.read_text().strip()

    log(f"Validating agent-created Machine CR '{AGENT_MACHINE_NAME}'...")

    # Poll for the Machine CR to appear (the daemon registers it
    # asynchronously after startup).
    timeout_secs = 120
    elapsed = 0
    machine_json = None
    while elapsed < timeout_secs:
        result = subprocess.run(
            [KUBECTL, "get", "machine", AGENT_MACHINE_NAME, "-o", "json"],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            machine_json = result.stdout
            log(f"Machine CR '{AGENT_MACHINE_NAME}' found after {elapsed}s")
            break
        if elapsed > 0 and elapsed % 15 == 0:
            log(f"  ({elapsed}s) Machine CR not yet created...")
        time.sleep(5)
        elapsed += 5
    else:
        die(f"Machine CR '{AGENT_MACHINE_NAME}' not found after {timeout_secs}s - "
            f"expected daemon to create it")

    machine = json.loads(machine_json)

    # Must NOT have the pre-created marker.
    annotations = machine.get("metadata", {}).get("annotations", {})
    if "e2e-test/precreated" in annotations:
        die("e2e-test/precreated annotation found - CR was not created by the agent")

    # Verify bootstrapTokenRef.
    k8s_spec = machine.get("spec", {}).get("kubernetes", {})
    token_ref = k8s_spec.get("bootstrapTokenRef", {}).get("name", "")
    expected_ref = f"bootstrap-token-{token_id}"
    if token_ref != expected_ref:
        die(f"bootstrapTokenRef mismatch: got '{token_ref}', expected '{expected_ref}'")

    log("bootstrapTokenRef is correct")

    expected_labels = expected_node_labels(node_config)
    actual_labels = k8s_spec.get("nodeLabels") or {}
    for key, value in expected_labels.items():
        actual = actual_labels.get(key)
        if actual != value:
            die(f"Machine CR nodeLabels mismatch for {key!r}: got {actual!r}, expected {value!r}")

    expected_taints = expected_node_taint_strings(node_config)
    actual_taints = k8s_spec.get("registerWithTaints") or []
    for taint in expected_taints:
        if taint not in actual_taints:
            die(f"Machine CR registerWithTaints missing {taint!r}: {actual_taints}")

    log("============================================")
    log("  Machine CR validation PASSED (created)")
    log("============================================")


# ---------------------------------------------------------------------------
# validate-node-reboot-operation
# ---------------------------------------------------------------------------
def validate_node_reboot_operation() -> None:
    """Validate that a NodeReboot MachineOperation restarts the agent node."""

    operation_name = f"e2e-node-reboot-{int(time.time())}"

    log(f"Validating NodeReboot operation for '{AGENT_MACHINE_NAME}'...")
    previous_boot_id = node_boot_id(AGENT_MACHINE_NAME)
    if not previous_boot_id:
        die(f"Node '{AGENT_MACHINE_NAME}' did not report a boot ID")
    log(f"Current node boot ID: {previous_boot_id}")

    run_quiet([KUBECTL, "delete", _machine_operation_resource(), operation_name,
               "--ignore-not-found"], check=False)

    create_machine_operation(operation_name, AGENT_MACHINE_NAME, "NodeReboot")

    operation = wait_for_machine_operation_complete(operation_name)
    status = operation.get("status", {})
    if status.get("message") != "NodeReboot completed":
        die(f"unexpected MachineOperation message: {status.get('message')!r}")

    conditions = status.get("conditions", [])
    completed_conditions = [
        c for c in conditions
        if c.get("type") == "Completed" and c.get("status") == "True" and c.get("reason") == "Succeeded"
    ]
    if not completed_conditions:
        die(f"MachineOperation missing Completed=True/Succeeded condition: {conditions}")

    new_boot_id = wait_for_node_boot_id_change(AGENT_MACHINE_NAME, previous_boot_id)
    wait_for_node_reboot_event(AGENT_MACHINE_NAME, new_boot_id)
    wait_for_node_ready(AGENT_MACHINE_NAME)

    log("============================================")
    log("  NodeReboot operation validation PASSED")
    log("============================================")
    kubectl(["get", _machine_operation_resource(), operation_name, "-o", "wide"])
    kubectl(["get", "node", AGENT_MACHINE_NAME, "-o", "wide"])


# ---------------------------------------------------------------------------
# validate-host-agent-upgrade
# ---------------------------------------------------------------------------
def validate_host_agent_upgrade() -> None:
    """Validate host-driven activation from a single-binary deployment."""

    marker = "e2e-host-agent-upgrade"
    candidate = VM_DIR / "unbounded-agent-host-upgrade"
    remote_candidate = "/var/tmp/unbounded-agent-host-upgrade"
    legacy_copy = "/var/tmp/unbounded-agent-host-upgrade-previous"

    log("Building host-driven agent upgrade candidate...")
    run([
        "go", "build",
        "-ldflags", f"-X github.com/Azure/unbounded/internal/version.Version={marker}",
        "-o", str(candidate),
        str(REPO_ROOT / "cmd" / "agent" / "main.go"),
    ], env={**os.environ, "GOOS": "linux", "GOARCH": "amd64"})
    scp_cmd(str(candidate), f"{SSH_TARGET}:{remote_candidate}")
    ssh_cmd(f"sudo chmod 0755 {remote_candidate}")

    operations_before = {
        item["metadata"]["name"]
        for item in json.loads(kubectl_capture([
            "get", _machine_operation_resource(), "-o", "json",
        ])).get("items", [])
    }

    before_current = read_daemon_current_target()
    if not before_current:
        die("daemon current binary symlink target was empty before host-driven upgrade")

    log(f"Converting managed layout to an existing single-binary deployment from {before_current}...")
    ssh_cmd(
        "set -eu; "
        f"sudo install -m 0755 {before_current} {legacy_copy}; "
        f"sudo rm -f {DAEMON_BINARY}; "
        f"sudo install -m 0755 {legacy_copy} {DAEMON_BINARY}; "
        f"sudo rm -f {DAEMON_BINARY_CURRENT} {DAEMON_BINARY_LAST_GOOD} "
        f"{DAEMON_BINARY_BLUE} {DAEMON_BINARY_GREEN}"
    )
    legacy_digest = ssh_capture(f"sudo sha256sum {DAEMON_BINARY} | awk '{{print $1}}'").strip()

    log("Running host-driven agent upgrade preflight...")
    preflight = ssh_capture(f"sudo {remote_candidate} agent-upgrade --preflight")
    print(preflight, flush=True)

    ssh_cmd(
        "set -eu; "
        f"test -f {DAEMON_BINARY}; test ! -L {DAEMON_BINARY}; "
        f"test ! -e {DAEMON_BINARY_CURRENT}; test ! -L {DAEMON_BINARY_CURRENT}; "
        f"test ! -e {DAEMON_BINARY_LAST_GOOD}; test ! -L {DAEMON_BINARY_LAST_GOOD}; "
        f"test ! -e {DAEMON_BINARY_BLUE}; test ! -e {DAEMON_BINARY_GREEN}"
    )

    log("Applying host-driven agent upgrade...")
    activation = ssh_capture(f"sudo {remote_candidate} agent-upgrade")
    if "activated host agent daemon" not in activation:
        die(f"unexpected host-driven activation output: {activation!r}")

    wait_for_daemon_active()
    after_current = read_daemon_current_target()
    last_good = read_daemon_last_good_target()
    if after_current != DAEMON_BINARY_GREEN:
        die(f"host-driven current target mismatch: got {after_current!r}, expected {DAEMON_BINARY_GREEN!r}")
    if last_good != DAEMON_BINARY_BLUE:
        die(f"host-driven last-good target mismatch: got {last_good!r}, expected {DAEMON_BINARY_BLUE!r}")

    preserved_digest = ssh_capture(f"sudo sha256sum {DAEMON_BINARY_BLUE} | awk '{{print $1}}'").strip()
    if preserved_digest != legacy_digest:
        die(f"host-driven activation did not preserve the previous binary: {preserved_digest!r} != {legacy_digest!r}")

    version_output = ssh_capture(f"sudo {DAEMON_BINARY_CURRENT} version")
    if marker not in version_output:
        die(f"activated host daemon does not contain candidate version marker: {version_output!r}")

    operations_after = {
        item["metadata"]["name"]
        for item in json.loads(kubectl_capture([
            "get", _machine_operation_resource(), "-o", "json",
        ])).get("items", [])
    }
    if operations_after != operations_before:
        die(
            "host-driven activation unexpectedly changed MachineOperations: "
            f"before={sorted(operations_before)!r}, after={sorted(operations_after)!r}"
        )

    wait_for_node_ready(AGENT_MACHINE_NAME)
    log("============================================")
    log("  Host-driven agent upgrade validation PASSED")
    log("============================================")


# ---------------------------------------------------------------------------
# validate-host-root / migration suite
# ---------------------------------------------------------------------------
# The copy a move from the legacy root makes beside the host root.
HOST_ROOT_STAGING = f"{HOST_ROOT}.staging"
# A file a host staged beside the host root before any agent was installed, as
# the docs suggest for a local OCI layout. Linking, moving and resetting the
# host root must leave it alone.
HOST_STAGED_FILE = f"{HOST_ROOT_PARENT}/images/e2e-staged/oci-layout"
HOST_STAGED_CONTENT = "staged-before-install"


def stage_host_files() -> None:
    """Stage HOST_STAGED_FILE on a host nothing is installed on yet."""

    if host_image().provisioning == "ignition":
        die("staging files before install needs a cloud-init host; an Ignition host boots with the agent")

    wait_for_cloud_init()
    ssh_cmd("sudo sh -c " + shlex.quote(
        f"mkdir -p {os.path.dirname(HOST_STAGED_FILE)} && printf %s {HOST_STAGED_CONTENT} > {HOST_STAGED_FILE}"
    ))
    log(f"Staged {HOST_STAGED_FILE} beside {HOST_ROOT}")


def validate_host_staged_files() -> None:
    """Assert HOST_STAGED_FILE is as stage_host_files left it."""

    result = ssh_capture_quiet(f"sudo cat {HOST_STAGED_FILE}")
    if result.returncode != 0 or result.stdout != HOST_STAGED_CONTENT:
        die(f"{HOST_STAGED_FILE}, staged beside {HOST_ROOT}, was changed or removed: "
            f"{(result.stdout + result.stderr).strip()!r}")
    log(f"{HOST_STAGED_FILE} is untouched")


def _wait_until(check: Callable[[], str], timeout_secs: int) -> None:
    """Call *check* every five seconds until it returns "", and fail with what it
    last returned if that takes longer than *timeout_secs*."""
    deadline = time.monotonic() + timeout_secs
    while problem := check():
        if time.monotonic() > deadline:
            die(problem)
        time.sleep(5)


def _daemon_unit_runs(binary_dir: str) -> None:
    """Assert the units run the agent's files in *binary_dir*: the daemon unit
    its current link, the recovery unit its script, and each machine's service
    override its lifecycle helper."""

    # The machine service override exists only for nspawn; the other modes run
    # the node as host units and have no machine to override.
    nspawn = isolation_mode() == "nspawn"
    override = " /etc/systemd/system/systemd-nspawn@*.service.d/override.conf" if nspawn else ""
    units = ssh_capture(
        "sudo sh -c 'cat /etc/systemd/system/unbounded-agent-daemon.service "
        f"/etc/systemd/system/unbounded-agent-daemon-recovery.service{override}'")
    wants = [f"ExecStart={binary_dir}/unbounded-agent-current daemon",
             f"ExecStart={binary_dir}/unbounded-agent-daemon-recovery.sh"]
    if nspawn:
        wants.append(f"={binary_dir}/unbounded-agent-nspawn-lifecycle nspawn-lifecycle post-start")
    for want in wants:
        if want not in units:
            die(f"the agent's units do not run {want!r}:\n{units}")


def _legacy_files_left() -> str:
    left = present_on_host(agent_files(LEGACY_HOST_ROOT))
    return f"agent files are still under {LEGACY_HOST_ROOT}: {left}" if left else ""


def validate_host_root() -> None:
    """Assert the agent is under a real directory at the host root, with nothing
    left under the legacy root and labels as SELinux policy gives them. The
    daemon removes the binary the install script seeds under the legacy root
    for older agents once it is running, so this waits for that first."""

    state = host_root_state()
    if state != "dir":
        die(f"{HOST_ROOT} is {state!r}; a host installed by this build must have a real directory there")

    _wait_until(_legacy_files_left, 120)

    script = textwrap.dedent(f"""
        set -eu
        for d in {HOST_ROOT_PARENT} {HOST_ROOT} {HOST_ROOT}/bin {HOST_ROOT}/libexec; do
            got=$(stat -c '%a %U' "$d")
            [ "$got" = "755 root" ] || {{ echo "$d is $got, expected 755 root"; exit 1; }}
        done
        current=$(readlink -f {DAEMON_BINARY_CURRENT})
        case "$current" in
            {DAEMON_BIN_DIR}/*) ;;
            *) echo "current binary $current is not under {DAEMON_BIN_DIR}"; exit 1 ;;
        esac
        if [ -e {HOST_ROOT_STAGING} ]; then echo "{HOST_ROOT_STAGING} is left from a move"; exit 1; fi
        if command -v selinuxenabled >/dev/null 2>&1 && selinuxenabled && command -v restorecon >/dev/null 2>&1; then
            relabel=$(restorecon -nvR {HOST_ROOT})
            if [ -n "$relabel" ]; then echo "labels differ from policy:"; echo "$relabel"; exit 1; fi
        fi
    """)
    result = ssh_capture_quiet("sudo bash -c " + shlex.quote(script))
    if result.returncode != 0:
        die(f"host root check failed: {(result.stdout + result.stderr).strip()}")

    _daemon_unit_runs(DAEMON_BIN_DIR)
    log(f"Agent is installed under {HOST_ROOT}, and nothing under {LEGACY_HOST_ROOT}")


def validate_host_root_linked() -> None:
    """Assert the host root is linked to the legacy root and the layout is unchanged.

    While the current or last-good binary is an agent released before the host
    root, the host keeps its files under the legacy root and only gains the
    link. The units keep naming the legacy paths, so an older agent rolled back
    to still finds its files.
    """

    state = host_root_state()
    if state != f"link:{LEGACY_HOST_ROOT}":
        die(f"{HOST_ROOT} is {state!r}; a host with an older agent in a slot must link it to {LEGACY_HOST_ROOT}")

    current = read_daemon_current_target()
    if not current.startswith(f"{LEGACY_HOST_ROOT}/bin/"):
        die(f"current binary resolves to {current!r}, not under {LEGACY_HOST_ROOT}/bin")

    _daemon_unit_runs(f"{LEGACY_HOST_ROOT}/bin")
    log(f"{HOST_ROOT} links to {LEGACY_HOST_ROOT}, and the legacy layout is unchanged")


def _daemon_executable() -> str:
    """Return the resolved executable of the running daemon, or ''."""

    return ssh_capture_quiet(
        "sudo sh -c 'pid=$(systemctl show -p MainPID --value unbounded-agent-daemon.service); "
        '[ "${pid:-0}" -gt 0 ] && readlink -f /proc/$pid/exe\''
    ).stdout.strip()


def _daemon_process() -> tuple[str, str]:
    """Return the daemon unit's main PID and its resolved executable, or "" for
    each that cannot be read."""

    out = ssh_capture_quiet(
        "sudo sh -c 'pid=$(systemctl show -p MainPID --value unbounded-agent-daemon.service); "
        'echo "$pid"; [ "${pid:-0}" -gt 0 ] && readlink -f /proc/$pid/exe\''
    ).stdout.split()
    pid = out[0] if out and out[0] != "0" else ""
    return pid, out[1] if len(out) > 1 else ""


def restarted_in_place_problem(pid_before: str, pid_after: str, exe_after: str, current: str) -> str:
    """Why a daemon an AgentUpgrade staged a binary for did not restart in
    place, or "" if it did: it must keep its PID and run the new current slot.
    The daemon re-executes itself rather than letting systemd restart it, so a
    new PID means it fell back to exiting, or systemd restarted it for another
    reason. Slots are compared by name: on a linked host, the daemon the
    upgrade starts may move the files to the host root, and the same slot then
    has a new path."""
    if not pid_before or pid_after != pid_before:
        return (f"the daemon's PID went from {pid_before or 'none'} to {pid_after or 'none'}; "
                "it did not restart in place")
    if not exe_after or os.path.basename(exe_after) != os.path.basename(current):
        return f"the daemon runs {exe_after!r}, not the current slot {current!r}"
    return ""


# Logged by the daemon command when it re-executes, and when it falls back to
# exiting for systemd to restart it; see cmd/agent/internal/cmd/daemon.go.
DAEMON_REEXEC_LOG = "re-executing the daemon in place"
DAEMON_REEXEC_FALLBACK_LOGS = ("could not re-execute the daemon", "could not resolve the daemon unit's binary")


def reexec_journal_problem(journal: str, binary_dir: str) -> str:
    """Why the daemon's current systemd invocation does not show it re-executing
    in place into *binary_dir*, or "" if it does. A restart by systemd starts a
    new invocation, so a re-execution logged in the current one happened in
    place."""
    for fallback in DAEMON_REEXEC_FALLBACK_LOGS:
        if fallback in journal:
            return f"the daemon fell back to a systemd restart: {fallback!r} in its journal"
    for line in journal.splitlines():
        if DAEMON_REEXEC_LOG in line and f"path={binary_dir}/" in line:
            return ""
    return f"the daemon's current invocation has no {DAEMON_REEXEC_LOG!r} into {binary_dir}"


def _daemon_invocation_journal() -> str:
    """Return the journal of the daemon unit's current systemd invocation."""

    return ssh_capture_quiet(
        "sudo sh -c 'id=$(systemctl show -p InvocationID --value unbounded-agent-daemon.service); "
        '[ -n "$id" ] && journalctl --no-pager -o cat _SYSTEMD_INVOCATION_ID="$id"\''
    ).stdout


def validate_host_root_moved() -> None:
    """Assert a host an older agent installed has been moved to the host root.

    The daemon copies the files at the first start after the AgentUpgrade that
    follows the last older agent out of the slots, points the units at the copy
    and restarts from it, and the restarted daemon removes the legacy files. The
    root is "moving" in between. The reboot that follows in the suite runs the
    rewritten units.
    """

    log(f"Waiting for the agent's files to move to {HOST_ROOT}...")
    _wait_until(lambda: "" if (state := host_root_state()) == "dir"
                else f"{HOST_ROOT} is {state!r}; the host was not moved to the host root", 300)

    log("Waiting for the daemon to run from the host root...")
    _wait_until(lambda: "" if (executable := _daemon_executable()).startswith(f"{DAEMON_BIN_DIR}/")
                else f"daemon runs {executable!r}, not a binary under {DAEMON_BIN_DIR}", 180)

    # The move's restart, like an AgentUpgrade's, re-executes in place.
    if problem := reexec_journal_problem(_daemon_invocation_journal(), DAEMON_BIN_DIR):
        die(problem)

    validate_host_root()
    log(f"The agent's files moved from {LEGACY_HOST_ROOT} to {HOST_ROOT}")


def _check_legacy_agent_version() -> None:
    """It is interpolated into URLs, file names and a shell command line."""
    if not re.fullmatch(r"v\d+\.\d+\.\d+", LEGACY_AGENT_VERSION):
        die(f"LEGACY_AGENT_VERSION must be a release tag such as v0.12.0, got {LEGACY_AGENT_VERSION!r}")


def run_legacy_agent(node_config: NodeConfig) -> None:
    """Install LEGACY_AGENT_VERSION, a release before the host root, as a host
    installed before the host root got it. This build's kubectl-unbounded
    renders the bootstrap payload and install script, which download that
    release's agent from its GitHub release.
    """

    _check_legacy_agent_version()

    # The bootstrap payload is still rendered by this build's kubectl-unbounded,
    # and the upgrades that follow serve this build's agent.
    prepare_agent_artifacts()

    previous = os.environ.get("AGENT_URL")
    os.environ["AGENT_URL"] = f"{LEGACY_AGENT_RELEASE_URL}/{LEGACY_AGENT_TARBALL}"
    try:
        run_agent(node_config)
    finally:
        if previous is None:
            os.environ.pop("AGENT_URL", None)
        else:
            os.environ["AGENT_URL"] = previous


def _download_legacy_agent_tarball() -> Path:
    """Return the legacy release's published agent archive, checksum verified.

    It holds LICENSE and NOTICE beside the agent, as published, so the
    downgrade also checks that this build's AgentUpgrade accepts a release
    archive with other files in it.
    """

    _check_legacy_agent_version()
    tarball = VM_DIR / f"unbounded-agent-{LEGACY_AGENT_VERSION}.tar.gz"
    checksums = http_get(f"{LEGACY_AGENT_RELEASE_URL}/checksums.txt")
    want = next((line.split()[0] for line in checksums.splitlines()
                 if line.split()[1:] == [LEGACY_AGENT_TARBALL]), "")
    if not want:
        die(f"{LEGACY_AGENT_VERSION} publishes no checksum for {LEGACY_AGENT_TARBALL}")

    download_file(f"{LEGACY_AGENT_RELEASE_URL}/{LEGACY_AGENT_TARBALL}", tarball)
    verify_sha256(tarball, want)

    return tarball


def validate_agent_downgrade_to_legacy() -> None:
    """Validate AgentUpgrade back to LEGACY_AGENT_VERSION, a release before the
    host root, while the host is still linked: the link must leave nothing an
    older agent cannot run with, and the host must not move while that agent is
    in a slot.
    """

    before_current = read_daemon_current_target()
    tarball = _download_legacy_agent_tarball()
    operation_name = f"e2e-agent-downgrade-{int(time.time())}"
    _serve_agent_upgrade_tarball(tarball, operation_name)

    wait_for_daemon_active()
    after_current = read_daemon_current_target()
    last_good = read_daemon_last_good_target()
    if after_current == before_current:
        die(f"downgrade did not switch the daemon current symlink (still points to {after_current})")
    if last_good != before_current:
        die(f"last-good symlink mismatch: got {last_good!r}, expected {before_current!r}")

    version_output = ssh_capture(f"sudo {DAEMON_BINARY_CURRENT} version")
    # A whole word, so v0.8.0 is not found in v10.8.0.
    if LEGACY_AGENT_VERSION.lstrip("v") not in (word.lstrip("v") for word in version_output.split()):
        die(f"current daemon is not {LEGACY_AGENT_VERSION}: {version_output!r}")

    validate_host_root_linked()
    wait_for_node_ready(AGENT_MACHINE_NAME)
    log("============================================")
    log(f"  Downgrade to {LEGACY_AGENT_VERSION} validation PASSED")
    log("============================================")


# ---------------------------------------------------------------------------
# validate-agent-upgrade-operation
# ---------------------------------------------------------------------------
def validate_agent_upgrade_operation(in_place: bool = True) -> None:
    """Validate AgentUpgrade stages a new daemon binary and updates symlinks.

    With *in_place*, the daemon that performs the upgrade must also restart in
    place: the same process, running the new binary. An agent released before
    that asks systemd to restart it instead, so the migration suite turns it off
    for the upgrades such an agent performs."""

    operation_name = f"e2e-agent-upgrade-{int(time.time())}"
    root_before = host_root_state()
    before_current = read_daemon_current_target()
    if not before_current:
        die("daemon current binary symlink target was empty")
    log(f"Current daemon binary before upgrade: {before_current}")
    pid_before = _daemon_process()[0] if in_place else ""

    tarball = VM_DIR / "unbounded-agent-upgrade-good.tar.gz"
    _build_agent_upgrade_tarball(tarball)
    operation = _serve_agent_upgrade_tarball(tarball, operation_name)

    status = operation.get("status", {})
    if status.get("message") != "AgentUpgrade completed":
        die(f"unexpected MachineOperation message: {status.get('message')!r}")

    wait_for_daemon_active()
    after_current = read_daemon_current_target()
    last_good = read_daemon_last_good_target()
    log(f"Current daemon binary after upgrade: {after_current}")
    log(f"Last-good daemon binary after upgrade: {last_good}")

    # On a host an older agent installed, the daemon this upgrade starts may
    # move the files to the host root, and the same slot then has a new path,
    # so slots are compared by name. The host root only ever goes from linked
    # to moving to moved, so an unchanged state means nothing moved in between,
    # and the paths must match exactly.
    moved = host_root_state() != root_before

    def slot(path: str) -> str:
        return os.path.basename(path) if moved else path

    if slot(after_current) == slot(before_current):
        die(f"AgentUpgrade did not switch the daemon current symlink (still points to {after_current})")
    if slot(last_good) != slot(before_current):
        die(f"last-good symlink mismatch: got {last_good!r}, expected {before_current!r}")

    if in_place:
        pid_after, exe_after = _daemon_process()
        if problem := restarted_in_place_problem(pid_before, pid_after, exe_after, after_current):
            die(problem)
        log(f"The daemon restarted in place as PID {pid_after}, running {exe_after}")

    log("============================================")
    log("  AgentUpgrade operation validation PASSED")
    log("============================================")
    kubectl(["get", _machine_operation_resource(), operation_name, "-o", "wide"])


# ---------------------------------------------------------------------------
# validate-agent-upgrade-rollback
# ---------------------------------------------------------------------------
def validate_agent_upgrade_rollback() -> None:
    """Validate systemd recovery rolls back from a failing upgraded daemon."""

    previous_good = read_daemon_current_target()
    if not previous_good:
        die("daemon current binary symlink target was empty")
    log(f"Current daemon binary before failing upgrade: {previous_good}")

    broken_operation_name = f"e2e-agent-upgrade-broken-{int(time.time())}"
    broken_tarball = VM_DIR / "unbounded-agent-upgrade-broken.tar.gz"
    _build_failing_agent_tarball(broken_tarball)
    broken_operation = _serve_agent_upgrade_tarball(
        broken_tarball, broken_operation_name, expect_complete=False)
    broken_status = broken_operation.get("status", {})
    log(f"Broken AgentUpgrade failure reason: {broken_status.get('reason')!r}")
    if "verify agent binary" not in broken_status.get("message", ""):
        die(f"unexpected broken AgentUpgrade failure message: {broken_status.get('message')!r}")
    if read_daemon_current_target() != previous_good:
        die("broken AgentUpgrade changed current daemon binary symlink")

    operation_name = f"e2e-agent-upgrade-rollback-{int(time.time())}"
    tarball = VM_DIR / "unbounded-agent-upgrade-daemon-bad.tar.gz"
    _build_daemon_failing_agent_tarball(tarball)
    failed_operation = _serve_agent_upgrade_tarball(tarball, operation_name, expect_complete=False)
    wait_for_daemon_current_target(previous_good)
    wait_for_daemon_active()
    failed_status = failed_operation.get("status", {})
    log(f"Rollback AgentUpgrade failure reason: {failed_status.get('reason')!r}")
    if AGENT_UPGRADE_ROLLBACK_MESSAGE_FRAGMENT not in failed_status.get("message", ""):
        die(f"unexpected rollback AgentUpgrade failure message: {failed_status.get('message')!r}")

    log("============================================")
    log("  AgentUpgrade rollback validation PASSED")
    log("============================================")
    kubectl(["get", _machine_operation_resource(), operation_name, "-o", "jsonpath={.status.reason}{'\\n'}{.status.message}{'\\n'}"])


# ---------------------------------------------------------------------------
# validate-node-repave-upgrade
# ---------------------------------------------------------------------------
def _next_patch_version(version: str) -> str:
    """Return the next Kubernetes patch version for a vMAJOR.MINOR.PATCH string."""

    base = version.strip().lstrip("v")
    parts = base.split(".")
    if len(parts) != 3 or not all(part.isdigit() for part in parts):
        die(f"Cannot derive patch upgrade from Kubernetes version {version!r}")

    parts[2] = str(int(parts[2]) + 1)
    return "v" + ".".join(parts)


def ensure_machine_configuration_for_repave(
    config_name: str,
    kubernetes_version: str,
    node_config: NodeConfig,
) -> None:
    """Create the per-machine MachineConfiguration if setup did not pre-create it."""

    result = subprocess.run(
        [KUBECTL, "get", "machineconfiguration", config_name],
        capture_output=True,
        text=True,
    )
    if result.returncode == 0:
        return

    output = result.stdout + result.stderr
    if "NotFound" not in output and "not found" not in output:
        die(f"failed to get MachineConfiguration '{config_name}': {output.strip()}")

    log(f"Creating MachineConfiguration '{config_name}' for repave validation...")
    kubernetes_template: dict[str, Any] = {"version": kubernetes_version}
    labels = expected_node_labels(node_config)
    taints = expected_node_taints(node_config)
    if labels:
        kubernetes_template["nodeLabels"] = labels
    if taints:
        kubernetes_template["registerWithTaints"] = taints

    manifest = {
        "apiVersion": "unbounded-cloud.io/v1alpha3",
        "kind": "MachineConfiguration",
        "metadata": {
            "name": config_name,
            "labels": {"e2e.unbounded-cloud.io/test": "agent-kind"},
        },
        "spec": {
            "updateStrategy": {"type": "OnDelete"},
            "template": {
                "kubernetes": kubernetes_template,
            },
        },
    }
    kubectl(["apply", "-f", "-"], input=json.dumps(manifest).encode())


# The node label a repave configuration carries to tell its versions apart.
CONFIG_VERSION_LABEL = "e2e.unbounded-cloud.io/config-version"


def publish_repave_configuration(node_config: NodeConfig, current_kubelet_version: str, config_version: str,
                                 kubernetes_version: str = "") -> tuple[int, str]:
    """Publish a new version of the Machine's MachineConfiguration, with node
    label CONFIG_VERSION_LABEL=*config_version* and, when given,
    *kubernetes_version*, and return the number and name of the
    MachineConfigurationVersion it produced. Without *kubernetes_version* the
    version stays, so the repave changes configuration only. Assigning it and
    deleting the Node is up to the caller."""
    config_name = MACHINE_CONFIG_NAME
    ensure_machine_configuration_for_repave(config_name, current_kubelet_version, node_config)
    manifest = json.loads(kubectl_capture(["get", "machineconfiguration", config_name, "-o", "json"]))
    metadata = manifest.setdefault("metadata", {})
    for key in ["creationTimestamp", "generation", "resourceVersion", "uid", "managedFields"]:
        metadata.pop(key, None)
    manifest.pop("status", None)
    kubernetes_template = manifest.setdefault("spec", {}).setdefault(
        "template", {},
    ).setdefault("kubernetes", {})
    if kubernetes_version:
        kubernetes_template["version"] = kubernetes_version
    kubernetes_template["nodeLabels"] = {
        **expected_node_labels(node_config),
        CONFIG_VERSION_LABEL: config_version,
    }
    kubectl(["apply", "-f", "-"], input=json.dumps(manifest).encode())
    wanted = (kubernetes_template.get("version"), config_version)

    timeout_secs = 120
    elapsed = 0
    while elapsed < timeout_secs:
        result = subprocess.run(
            [KUBECTL, "get", "machineconfigurationversion",
             "-l", f"unbounded-cloud.io/machine-configuration={config_name}", "-o", "json"],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            mcvs = json.loads(result.stdout).get("items", [])
            matching_mcvs = []
            for mcv in mcvs:
                kubernetes = mcv.get("spec", {}).get("template", {}).get("kubernetes", {})
                if (kubernetes.get("version"), (kubernetes.get("nodeLabels") or {}).get(CONFIG_VERSION_LABEL)) == wanted:
                    matching_mcvs.append(mcv)
            if matching_mcvs:
                latest = max(matching_mcvs, key=lambda mcv: mcv.get("spec", {}).get("version", 0))
                number = latest.get("spec", {}).get("version", 0)
                name = latest.get("metadata", {}).get("name", "")
                if number == 0 or not name:
                    die("Resolved target MachineConfigurationVersion was empty")
                log(f"MachineConfigurationVersion '{name}' is ready")
                return number, name
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"  ({elapsed}s) waiting for an MCV with Kubernetes {wanted[0]} and {CONFIG_VERSION_LABEL}={config_version}...")
        time.sleep(5)
        elapsed += 5

    print_controller_logs(UNBOUNDED_NS, "app=machina-controller")
    die(f"No MachineConfigurationVersion reached Kubernetes {wanted[0]} and {CONFIG_VERSION_LABEL}={config_version} "
        f"after {timeout_secs}s")
    raise AssertionError("unreachable")


def assign_repave_configuration(number: int, name: str) -> None:
    """Assign the Machine to MachineConfigurationVersion *name*, number *number*."""
    log(f"Assigning Machine '{AGENT_MACHINE_NAME}' to {name}...")
    run([KUBECTL_UNBOUNDED, "machine", "config", "assign", AGENT_MACHINE_NAME,
         "--config", MACHINE_CONFIG_NAME, "--version", str(number)])


def repave_with_config_change(node_config: NodeConfig, purpose: str) -> None:
    """Publish and assign a configuration that only changes a node label, so
    the repave changes no binaries, and delete the Node to start the repave.
    Waiting for the node to come back is up to the caller."""
    current = node_kubelet_version(AGENT_MACHINE_NAME)
    if not current:
        die(f"Node '{AGENT_MACHINE_NAME}' did not report a kubelet version")
    number, name = publish_repave_configuration(node_config, current, f"{purpose}-{int(time.time())}")
    assign_repave_configuration(number, name)
    log(f"Deleting Node '{AGENT_MACHINE_NAME}' to trigger a configuration-only repave ({purpose})...")
    kubectl(["delete", "node", AGENT_MACHINE_NAME])


def validate_node_repave_upgrade(node_config: NodeConfig) -> None:
    """Validate OnDelete repave applies a new MCV Kubernetes version."""

    current_kubelet_version = node_kubelet_version(AGENT_MACHINE_NAME)
    if not current_kubelet_version:
        die(f"Node '{AGENT_MACHINE_NAME}' did not report a kubelet version")
    target_kubelet_version = _next_patch_version(current_kubelet_version)

    log("Validating OnDelete repave upgrade...")
    log(f"Current kubelet version: {current_kubelet_version}")
    log(f"Target kubelet version: {target_kubelet_version}")

    target_version_number, target_mcv = publish_repave_configuration(
        node_config, current_kubelet_version, "v3", kubernetes_version=target_kubelet_version)

    if isolation_mode() == "nspawn":
        old_nspawn = active_nspawn_machine()
        create_bpffs_sentinel(old_nspawn)
    else:
        old_marker = isolation_node_marker()
        if isolation_mode() == "container":
            old_slot = active_container_slot()
            create_container_bpffs_sentinel(old_slot)

    assign_repave_configuration(target_version_number, target_mcv)

    log(f"Deleting Node '{AGENT_MACHINE_NAME}' to trigger OnDelete repave...")
    kubectl(["delete", "node", AGENT_MACHINE_NAME])
    wait_for_node_absent(AGENT_MACHINE_NAME)
    wait_for_node()
    if isolation_mode() == "nspawn":
        new_nspawn = active_nspawn_machine()
        if new_nspawn == old_nspawn:
            die(f"repave did not switch nspawn machines: still using {new_nspawn}")
        assert_bpffs_sentinel_absent(new_nspawn)
    else:
        # none flips its current link to the new version; container switches
        # slots like nspawn. Either way the marker must change.
        new_marker = isolation_node_marker()
        if new_marker == old_marker:
            die(f"repave did not replace the {isolation_mode()} node stack: still {new_marker!r}")
        if isolation_mode() == "container":
            new_slot = active_container_slot()
            if new_slot == old_slot:
                die(f"repave did not switch container slots: still using {new_slot}")
            assert_container_bpffs_sentinel_absent(new_slot)
        if applied_isolation() != isolation_mode():
            die("repave changed the isolation mode")
    wait_for_node_kubelet_version(AGENT_MACHINE_NAME, target_kubelet_version)
    node = json.loads(kubectl_capture(["get", "node", AGENT_MACHINE_NAME, "-o", "json"]))
    _assert_expected_node_config(node, node_config)

    machine = json.loads(kubectl_capture(["get", "machine", AGENT_MACHINE_NAME, "-o", "json"]))
    status_config = machine.get("status", {}).get("configuration", {})
    if status_config.get("version") != target_version_number or status_config.get("versionName") != target_mcv:
        die(f"Machine status.configuration did not record {target_mcv}: {status_config}")

    conditions = machine.get("status", {}).get("conditions", [])
    repave_applied = [
        c for c in conditions
        if c.get("type") == "RepavePending" and c.get("status") == "False" and c.get("reason") == "Applied"
    ]
    if not repave_applied:
        die(f"Machine missing RepavePending=False/Applied condition: {conditions}")

    log("============================================")
    log("  OnDelete repave upgrade validation PASSED")
    log("============================================")
    kubectl(["get", "machine", AGENT_MACHINE_NAME, "-o", "wide"])
    kubectl(["get", "node", AGENT_MACHINE_NAME, "-o", "wide"])

# A DaemonSet whose pod is not host-network, pinned to the agent node.
POD_CIDR_DAEMONSET = "e2e-pod-cidr"


def node_pod_cidrs(node: dict[str, Any]) -> list[str]:
    """Return the pod CIDRs a Node object was assigned."""
    spec = node.get("spec", {})
    return spec.get("podCIDRs") or ([spec["podCIDR"]] if spec.get("podCIDR") else [])


def pod_ips_outside_cidrs(pods: list[dict[str, Any]], cidrs: list[str]) -> list[str]:
    """Return "<namespace>/<name> <ip>" for every IP of a running pod in *pods*
    that is not host-network, is not being deleted and lies in none of *cidrs*."""
    networks = [ipaddress.ip_network(cidr, strict=False) for cidr in cidrs]
    outside = []
    for pod in pods:
        metadata, spec, status = pod.get("metadata", {}), pod.get("spec", {}), pod.get("status", {})
        if spec.get("hostNetwork") or metadata.get("deletionTimestamp") or status.get("phase") != "Running":
            continue
        ips = [entry.get("ip", "") for entry in status.get("podIPs") or []]
        if not ips and status.get("podIP"):
            ips = [status["podIP"]]
        for ip in filter(None, ips):
            if not any(ipaddress.ip_address(ip) in network for network in networks):
                outside.append(f"{metadata.get('namespace', '')}/{metadata.get('name', '')} {ip}")
    return outside


def pod_cidr_daemonset() -> dict[str, Any]:
    """Return the DaemonSet validate_none_repave_pod_cidr runs on the agent node."""
    return {
        "apiVersion": "apps/v1",
        "kind": "DaemonSet",
        "metadata": {"name": POD_CIDR_DAEMONSET, "namespace": TEST_NS},
        "spec": {
            "selector": {"matchLabels": {"app": POD_CIDR_DAEMONSET}},
            "template": {
                "metadata": {"labels": {"app": POD_CIDR_DAEMONSET}},
                "spec": {
                    "affinity": {"nodeAffinity": {"requiredDuringSchedulingIgnoredDuringExecution": {
                        "nodeSelectorTerms": [{"matchFields": [
                            {"key": "metadata.name", "operator": "In", "values": [AGENT_MACHINE_NAME]},
                        ]}],
                    }}},
                    "tolerations": [{"operator": "Exists"}],
                    "terminationGracePeriodSeconds": 1,
                    "containers": [{"name": "sleep", "image": E2E_WORKLOAD_IMAGE, "command": ["sleep", "infinity"]}],
                },
            },
        },
    }


def agent_node_pods() -> list[dict[str, Any]]:
    """Return every pod bound to the agent node, in every namespace."""
    return json.loads(kubectl_capture(["get", "pods", "-A", "--field-selector", f"spec.nodeName={AGENT_MACHINE_NAME}",
                                       "-o", "json"])).get("items", [])


def _pod_cidr_daemonset_problem() -> str:
    """Return "" once the DaemonSet's pod runs on the agent node."""
    running = [pod for pod in agent_node_pods()
               if pod.get("metadata", {}).get("labels", {}).get("app") == POD_CIDR_DAEMONSET
               and not pod.get("metadata", {}).get("deletionTimestamp")
               and pod.get("status", {}).get("phase") == "Running" and pod.get("status", {}).get("podIP")]
    return "" if running else f"the {POD_CIDR_DAEMONSET} DaemonSet pod is not running on {AGENT_MACHINE_NAME}"


def validate_none_repave_pod_cidr(node_config: NodeConfig) -> None:
    """In none mode, run a DaemonSet whose pod is not host-network, repave the
    node with a configuration-only change and assert every pod IP on the node
    that is not host-network lies in the new Node's spec.podCIDR. The Node is
    created again by the repave and can be given another range; a node stack
    that kept the old range hands out addresses that do not route. Other modes
    skip it."""
    if isolation_mode() != "none":
        log(f"Skipping the repave pod CIDR check in {isolation_mode()} mode")
        return
    ns_yaml = capture([KUBECTL, "create", "namespace", TEST_NS, "--dry-run=client", "-o", "yaml"])
    kubectl(["apply", "-f", "-"], input=ns_yaml.encode())
    kubectl(["apply", "-f", "-"], input=json.dumps(pod_cidr_daemonset()).encode())
    _wait_until(_pod_cidr_daemonset_problem, 300)
    before = node_pod_cidrs(json.loads(kubectl_capture(["get", "node", AGENT_MACHINE_NAME, "-o", "json"])))

    repave_with_config_change(node_config, "pod-cidr")
    wait_for_node_absent(AGENT_MACHINE_NAME)
    wait_for_node()
    after = node_pod_cidrs(json.loads(kubectl_capture(["get", "node", AGENT_MACHINE_NAME, "-o", "json"])))
    if not after:
        die(f"the repaved Node '{AGENT_MACHINE_NAME}' has no spec.podCIDR")
    log(f"Pod CIDRs before the repave {before}, after {after}"
        + ("" if before != after else " (the same range was assigned again)"))

    _wait_until(_pod_cidr_daemonset_problem, 300)

    def outside() -> str:
        found = pod_ips_outside_cidrs(agent_node_pods(), after)
        return f"pods on the repaved node have IPs outside its pod CIDRs {after}: {found}" if found else ""

    _wait_until(outside, 180)
    kubectl(["delete", "daemonset", POD_CIDR_DAEMONSET, "-n", TEST_NS, "--ignore-not-found"])
    log(f"Every pod on the repaved none node has an IP in {after}")


# What the none operator logs when a repave starts and ends
# (cmd/agent/internal/daemon/nodeoperator_none.go RepaveNode).
NONE_REPAVE_STARTED = "starting node upgrade"
NONE_REPAVE_COMPLETED = "node upgrade completed"


def daemon_kill_during_repave_script(since: int, timeout_secs: int) -> str:
    """Return a host shell script that waits until the daemon has logged, since
    host time *since*, the start of a none repave and SIGKILLs its main
    process, as a crash would. systemctl kill signals every process in the
    unit and can fail with EINVAL for one of them, which leaves the repave
    running. It prints killed and exits 0, or prints finished and exits 2 when the repave was
    already over, or prints timeout and exits 1."""
    unit = "unbounded-agent-daemon.service"
    return textwrap.dedent(f"""\
        end=$(( $(date +%s) + {timeout_secs} ))
        while [ "$(date +%s)" -lt "$end" ]; do
          logs=$(journalctl -u {unit} --since @{since} -o cat --no-pager 2>/dev/null)
          case "$logs" in *"{NONE_REPAVE_COMPLETED}"*) echo finished; exit 2;; esac
          case "$logs" in *"{NONE_REPAVE_STARTED}"*)
            pid=$(systemctl show -p MainPID --value {unit})
            if [ "${{pid:-0}}" -gt 0 ] && kill -KILL "$pid"; then echo killed; exit 0; fi
            echo "no daemon main PID to kill (MainPID=${{pid}})"; exit 1;;
          esac
          sleep 0.2
        done
        echo timeout
        exit 1
        """)


def validate_none_repave_survives_daemon_kill(node_config: NodeConfig) -> None:
    """In none mode, SIGKILL the agent daemon while it runs a configuration-only
    repave and assert the daemon restarts, the Node comes back Ready and
    containerd and kubelet run. Other modes skip it."""
    if isolation_mode() != "none":
        log(f"Skipping the daemon kill during a repave in {isolation_mode()} mode")
        return
    since = int(ssh_capture("date +%s"))
    script = daemon_kill_during_repave_script(since, 300)
    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
        watcher = pool.submit(ssh_capture_quiet, f"sudo sh -c {shlex.quote(script)}")
        repave_with_config_change(node_config, "daemon-kill")
        result = watcher.result()
    outcome = result.stdout.strip()
    if result.returncode != 0 or outcome != "killed":
        die(f"could not kill the daemon during the none repave: {outcome or result.stderr.strip()!r} "
            f"(exit {result.returncode})")
    log("Killed the agent daemon with SIGKILL during the none repave")
    wait_for_daemon_active()
    wait_for_node()
    validate_isolation_mode()
    log("The none node came back Ready, with containerd and kubelet active, after the daemon was killed mid-repave")


# ---------------------------------------------------------------------------
# isolation mode change (spec.isolation declared, applied by the next repave)
# ---------------------------------------------------------------------------
MIGRATION_TIMEOUT_SECS = int(os.environ.get("MIGRATION_TIMEOUT", "900"))
# How long a failed change is watched to prove nothing retries it.
RETRY_SOAK_SECS = int(os.environ.get("RETRY_SOAK", "60"))


def set_effective_isolation(mode: str) -> None:
    """Make the helpers that branch on the isolation mode follow a mode change."""
    global ISOLATION_MODE  # noqa: PLW0603
    ISOLATION_MODE = mode


# Ordered mode pairs the daemon changes in place (cmd/agent/internal/migrate.Plan).
# In place needs a target with a slot of its own beside the source; none has no
# slot, so only nspawn and container change in place, in both directions, and
# any pair involving none is a reprovision.
IN_PLACE_PAIRS: frozenset[tuple[str, str]] = frozenset({("nspawn", "container"), ("container", "nspawn")})


def expected_change_strategy(source: str, target: str) -> str:
    """Return the strategy the daemon records in status.isolationChange for a
    change from source to target, lower case. The harness does not choose it."""
    return "inplace" if (source, target) in IN_PLACE_PAIRS else "reprovision"


def set_allow_reprovision(allowed: bool) -> None:
    """Set or remove the Machine annotation that allows a mode change by
    reprovision. Without it the daemon refuses such a change."""
    value = f"{ALLOW_REPROVISION_ANNOTATION}=true" if allowed else f"{ALLOW_REPROVISION_ANNOTATION}-"
    kubectl(["annotate", "machine", AGENT_MACHINE_NAME, "--overwrite", value])


def isolation_change_view() -> dict[str, Any]:
    """Return the Machine's status.isolationChange (targetMode, phase, message,
    strategy, reason, lastTransitionTime), or an empty dict before any change."""
    machine = json.loads(kubectl_capture(["get", "machine", AGENT_MACHINE_NAME, "-o", "json"]))
    return machine.get("status", {}).get("isolationChange") or {}


def declare_isolation_spec(mode: str) -> None:
    """Declare the intended mode in spec.isolation, as an operator does. Nothing
    moves until the node's next repave."""
    kubectl(["patch", "machine", AGENT_MACHINE_NAME, "--type=merge", "-p",
             json.dumps({"spec": {"isolation": mode}})])


def wait_for_isolation_change(target: str, phase: str, previous: dict[str, Any],
                              timeout_secs: int | None = None) -> dict[str, Any]:
    """Wait for a change to *target* that reached a terminal phase after
    *previous* was read, and require that phase to be *phase*. A new attempt is
    told apart from an old one by lastTransitionTime, so a stale Succeeded or
    Failed for the same target is not mistaken for the new result."""
    limit = timeout_secs or MIGRATION_TIMEOUT_SECS
    deadline = time.monotonic() + limit
    while True:
        change = isolation_change_view()
        if (change.get("targetMode") == target and change.get("phase") in ("Succeeded", "Failed")
                and change.get("lastTransitionTime") != previous.get("lastTransitionTime")):
            if change["phase"] != phase:
                die(f"the change to {target} ended {change['phase']}, expected {phase}: {change.get('message', '')!r}")
            return change
        if time.monotonic() > deadline:
            dump_node_stack_diagnostics()
            die(f"no {phase} status.isolationChange for {target} after {limit}s (last seen: {change})")
        time.sleep(5)


def validate_change_pending(source: str, target: str, marker: str, previous: dict[str, Any]) -> None:
    """Assert that declaring *target* only reports a drift: the controller sets
    IsolationDrift True, and the node, its applied mode and its stack are as they
    were. An earlier failed or refused change to the same target keeps showing
    as ChangeFailed or ChangeRefused until the next attempt."""
    allowed = {"AppliedModeDiffers"}
    if previous.get("phase") == "Failed" and previous.get("targetMode") == target:
        allowed.add(failed_change_reason(previous))
    deadline = time.monotonic() + 180
    while True:
        view = machine_isolation_view()
        drift = view["drift"] or {}
        if (view["spec"] == target and view["observed"] == source and drift.get("status") == "True"
                and drift.get("reason") in allowed):
            break
        if time.monotonic() > deadline:
            die(f"declaring spec.isolation={target} on a {source} node did not show a drift: {view}")
        time.sleep(5)
    if isolation_node_marker() != marker or applied_isolation() != source:
        die(f"declaring spec.isolation={target} moved the node; it must wait for the next repave")
    log(f"spec.isolation={target} declared; IsolationDrift is {drift.get('reason')} and the {source} node did not move")


def change_isolation_mode(node_config: NodeConfig, target: str) -> None:
    """Change the mode the way an operator does: declare it in spec.isolation,
    check nothing moves, allow the reprovision when the pair needs one, delete
    the Node to trigger the repave, and assert the change succeeded with the
    strategy the pair calls for, the Node came back with its identity, the new
    mode is applied and reported, drift is gone and a workload runs. The
    reprovision opt-in is removed again afterward, so a later refusal check
    starts without it."""
    source = applied_isolation()
    strategy = expected_change_strategy(source, target)
    previous = isolation_change_view()
    marker = isolation_node_marker()
    declare_isolation_spec(target)
    validate_change_pending(source, target, marker, previous)
    if strategy == "reprovision":
        set_allow_reprovision(True)
    log(f"Deleting Node '{AGENT_MACHINE_NAME}' to trigger the repave that applies spec.isolation={target}...")
    kubectl(["delete", "node", AGENT_MACHINE_NAME])
    change = wait_for_isolation_change(target, "Succeeded", previous)
    if (change.get("strategy") or "").lower() != strategy:
        die(f"{source} -> {target} used strategy {change.get('strategy')!r}, expected {strategy}")
    if strategy == "reprovision":
        set_allow_reprovision(False)
    set_effective_isolation(target)
    wait_for_node()
    validate_isolation_mode()
    validate_isolation_status()
    view = machine_isolation_view()
    drift = view["drift"] or {}
    if view["spec"] != target or view["observed"] != target or drift.get("status") != "False" \
            or drift.get("reason") != "AppliedModeMatches":
        die(f"after the change to {target}: spec={view['spec']!r} observed={view['observed']!r} drift={drift}")
    node = json.loads(kubectl_capture(["get", "node", AGENT_MACHINE_NAME, "-o", "json"]))
    _assert_expected_node_config(node, node_config)
    validate_workload()
    log(f"Isolation change {source} -> {target} ({strategy}) PASSED")


def assert_no_automatic_retry(change: dict[str, Any], soak_secs: int | None = None) -> None:
    """Assert a failed change is left alone: status.isolationChange keeps the
    same failed attempt, so nothing retried it without a new trigger (the next
    Node deletion or configuration change)."""
    soak = RETRY_SOAK_SECS if soak_secs is None else soak_secs
    deadline = time.monotonic() + soak
    while time.monotonic() < deadline:
        time.sleep(10)
        now = isolation_change_view()
        if now.get("lastTransitionTime") != change.get("lastTransitionTime") or now.get("phase") != "Failed":
            die(f"a failed isolation change was retried without a new trigger: {change} -> {now}")
    log(f"The failed change to {change.get('targetMode')} was not retried in {soak}s")


# status.isolationChange reasons of a change the agent refused before touching
# the node; the controller reports them as ChangeRefused, any other failure as
# ChangeFailed (cmd/machina/internal/controller/isolation_conditions.go).
REASON_REPROVISION_NOT_ALLOWED = "ReprovisionNotAllowed"
REASON_EXPERIMENTAL_NOT_ENABLED = "ExperimentalNotEnabled"
REFUSED_CHANGE_REASONS = (REASON_REPROVISION_NOT_ALLOWED, REASON_EXPERIMENTAL_NOT_ENABLED, "UnsupportedMode")
# How long a change may stay InProgress before the controller calls it
# ChangeStale (isolationChangeStaleAfter).
CHANGE_STALE_AFTER_SECS = 2 * 3600


def failed_change_reason(change: dict[str, Any]) -> str:
    """Return the IsolationDrift reason the controller sets for a Failed change."""
    return "ChangeRefused" if change.get("reason") in REFUSED_CHANGE_REASONS else "ChangeFailed"


def validate_change_failed_condition(target: str, change: dict[str, Any]) -> None:
    """Assert IsolationDrift reports the failed change for *target* as
    ChangeFailed, or ChangeRefused for a refusal, and carries the failure text."""
    want = failed_change_reason(change)
    deadline = time.monotonic() + 120
    while True:
        drift = machine_isolation_view()["drift"] or {}
        if drift.get("status") == "True" and drift.get("reason") == want:
            break
        if time.monotonic() > deadline:
            die(f"IsolationDrift is {drift.get('status')}/{drift.get('reason')} after the failed change to "
                f"{target}, expected True/{want}")
        time.sleep(5)
    if change.get("message") and change["message"].split(" (")[0] not in drift.get("message", ""):
        die(f"the {want} message does not carry the failure: {drift.get('message')!r} vs {change.get('message')!r}")


def other_isolation_mode(mode: str) -> str:
    """Return a mode the node can reach from *mode* only by reprovision: none
    for nspawn and container, nspawn for none."""
    return "nspawn" if mode == "none" else "none"


def validate_reprovision_refused() -> None:
    """Declare a mode the node can only reach by reprovision, without the
    allow-reprovision opt-in, and assert the agent refuses it: the change is
    Failed with reason ReprovisionNotAllowed, IsolationDrift reports
    ChangeRefused, the repave the Node deletion triggered still brings the node
    back in its applied mode, and nothing retries the change. The spec is then
    set back to the applied mode."""
    source = applied_isolation()
    target = other_isolation_mode(source)
    if expected_change_strategy(source, target) != "reprovision":
        die(f"{source} -> {target} is not a reprovision; the refusal check needs one")
    set_allow_reprovision(False)
    previous = isolation_change_view()
    marker = isolation_node_marker()
    declare_isolation_spec(target)
    validate_change_pending(source, target, marker, previous)
    log(f"Deleting Node '{AGENT_MACHINE_NAME}' without {ALLOW_REPROVISION_ANNOTATION}; the change to {target} "
        "must be refused...")
    kubectl(["delete", "node", AGENT_MACHINE_NAME])
    change = wait_for_isolation_change(target, "Failed", previous)
    if change.get("reason") != REASON_REPROVISION_NOT_ALLOWED:
        die(f"the change to {target} failed with reason {change.get('reason')!r}, expected "
            f"{REASON_REPROVISION_NOT_ALLOWED}: {change.get('message', '')!r}")
    if change.get("strategy") and change["strategy"].lower() != "reprovision":
        die(f"the refused change records strategy {change['strategy']!r}, expected reprovision")
    # The refusal does not stop the repave: it goes ahead in the applied mode.
    wait_for_node()
    if applied_isolation() != source:
        die(f"a refused change left the applied mode at {applied_isolation()!r}, expected {source!r}")
    validate_isolation_mode()
    validate_change_failed_condition(target, change)
    assert_no_automatic_retry(change)
    validate_no_reprovision_handoff()
    declare_isolation_spec(source)
    validate_isolation_status()
    validate_workload()
    log(f"The change {source} -> {target} was refused without {ALLOW_REPROVISION_ANNOTATION} and the node "
        f"stayed in {source}")


def validate_no_reprovision_handoff(timeout_secs: int = 120) -> None:
    """Assert no reprovision handoff is left on the host: no unit to run it and
    no staged agent or target configuration, which carries the bootstrap
    token. A handoff that succeeded is cleaned up by the daemon that reports
    it, one that gave up removes its own unit and staged files, and a refused
    change never stages one. The daemon may clean up just after it reports the
    change, so the check waits up to *timeout_secs* for that."""

    def leftover() -> str:
        found = present_on_host([
            f"/etc/systemd/system/{REPROVISION_UNIT}",
            f"{REPROVISION_DIR}/config.json",
            f"{REPROVISION_DIR}/unbounded-agent",
        ])
        if found:
            return f"a reprovision handoff was left on the host: {found}"
        state = ssh_capture_quiet(f"sudo systemctl is-active {REPROVISION_UNIT}").stdout.strip()
        if state in ("active", "activating"):
            return f"{REPROVISION_UNIT} is still {state}"
        return ""

    _wait_until(leftover, timeout_secs)
    log("No reprovision handoff unit or staged configuration is left on the host")


# The nftables flush the agent installs in every mode
# (pkg/agent/phases/host/configure_nftables.go): its unit, the links that
# enable it (multi-user.target in none, the nspawn machines in nspawn) and the
# rules file it loads. Left after a reset, it flushes the ruleset of whatever
# the host runs next at every boot.
NFTABLES_FLUSH_UNIT = "nftables-flush.service"
NFTABLES_FLUSH_ARTIFACTS = (
    f"/etc/systemd/system/{NFTABLES_FLUSH_UNIT}",
    f"/etc/systemd/system/multi-user.target.wants/{NFTABLES_FLUSH_UNIT}",
    f"/etc/systemd/system/systemd-nspawn@.service.requires/{NFTABLES_FLUSH_UNIT}",
    "/etc/unbounded/kube/nftables-clear.nft",
)


def nftables_flush_leftover(present: list[str], enabled_state: str) -> str:
    """Return what a reset left of the nftables flush, or "" when nothing is
    left. *present* are the NFTABLES_FLUSH_ARTIFACTS still on the host and
    *enabled_state* is what `systemctl is-enabled` printed for the unit: empty
    or not-found once the unit is gone."""
    problems = []
    if present:
        problems.append(f"still present: {', '.join(present)}")
    state = enabled_state.strip()
    if state not in ("", "not-found"):
        problems.append(f"systemctl is-enabled {NFTABLES_FLUSH_UNIT} prints {state!r}")
    return "reset left the nftables flush on the host: " + "; ".join(problems) if problems else ""


def validate_nftables_flush_removed() -> None:
    """Assert reset removed the nftables flush unit, its enablement and its
    rules file."""
    present = present_on_host(list(NFTABLES_FLUSH_ARTIFACTS))
    state = ssh_capture_quiet(f"systemctl is-enabled {NFTABLES_FLUSH_UNIT}").stdout
    problem = nftables_flush_leftover(present, state)
    if problem:
        die(problem)
    log(f"Reset removed {NFTABLES_FLUSH_UNIT} and its rules file")


def reset_agent_on_host() -> None:
    """Run `unbounded-agent reset` on the host, as an operator does without the
    control plane, and assert the node stack of the mode under test, the
    agent's files, the nftables flush and any reprovision handoff are gone. The
    Node object is removed separately, as reset only cleans up the host."""
    log(f"Running unbounded-agent reset on the host ({isolation_mode()} mode)...")
    ssh_cmd(f"sudo {DAEMON_BINARY} reset")
    run_quiet([KUBECTL, "delete", "node", AGENT_MACHINE_NAME, "--ignore-not-found"], check=False)
    wait_for_node_absent(AGENT_MACHINE_NAME)
    validate_node_stack_removed()
    validate_reset_cleanup()
    validate_nftables_flush_removed()
    validate_no_reprovision_handoff()
    log(f"unbounded-agent reset left a clean host in {isolation_mode()} mode")


def applied_config_opts_in_to_container() -> bool:
    """Report whether the applied config of the host sets
    Experimental.ContainerIsolation, without which the agent refuses the
    container mode."""
    for path in applied_config_files():
        doc = json.loads(ssh_capture(f"sudo cat {path}"))
        if (doc.get("Experimental") or {}).get("ContainerIsolation"):
            return True
    return False


def validate_experimental_refused() -> None:
    """Declare container on a host whose agent config does not opt in to the
    experimental mode and assert the agent refuses it: the change is Failed
    with reason ExperimentalNotEnabled, IsolationDrift reports ChangeRefused,
    the repave the Node deletion triggered still brings the node back in its
    applied mode, and nothing retries the change. The spec is then set back to
    the applied mode. A host bootstrapped with
    --experimental-container-isolation opts in, so there is nothing to refuse."""
    source = applied_isolation()
    if source == "container" or applied_config_opts_in_to_container():
        log("The host opts in to the experimental container mode; nothing to refuse")
        return
    previous = isolation_change_view()
    marker = isolation_node_marker()
    declare_isolation_spec("container")
    validate_change_pending(source, "container", marker, previous)
    log(f"Deleting Node '{AGENT_MACHINE_NAME}'; the change to the experimental container mode must be refused...")
    kubectl(["delete", "node", AGENT_MACHINE_NAME])
    change = wait_for_isolation_change("container", "Failed", previous)
    if change.get("reason") != REASON_EXPERIMENTAL_NOT_ENABLED:
        die(f"the change to container failed with reason {change.get('reason')!r}, expected "
            f"{REASON_EXPERIMENTAL_NOT_ENABLED}: {change.get('message', '')!r}")
    wait_for_node()
    if applied_isolation() != source:
        die(f"a refused change left the applied mode at {applied_isolation()!r}, expected {source!r}")
    validate_isolation_mode()
    validate_change_failed_condition("container", change)
    assert_no_automatic_retry(change)
    validate_no_reprovision_handoff()
    declare_isolation_spec(source)
    validate_isolation_status()
    validate_workload()
    log(f"The change {source} -> container was refused without the experimental opt-in and the node "
        f"stayed in {source}")


def active_node_slot() -> str:
    """Return the slot the node stack of the mode under test runs in. Only
    nspawn and container have more than one slot; none always uses kube1."""
    mode = isolation_mode()
    if mode == "nspawn":
        return active_nspawn_machine()
    if mode == "container":
        return active_container_slot()
    return "kube1"


def alternate_node_slot() -> str:
    """Return the slot an in-place mode change prepares its target in."""
    active = active_node_slot()
    return next(name for name in NSPAWN_MACHINE_NAMES if name != active)


def applied_config_name(mode: str, slot: str) -> str:
    """Return the file name stem of a slot's applied config
    (goalstates.AppliedConfigName): the slot for nspawn, <mode>-<slot> otherwise."""
    return slot if mode == "nspawn" else f"{mode}-{slot}"


def inject_migration_target_fault(target: str) -> str:
    """Make the target of an in-place change fail at the persist step, after the
    source has stopped and the target has started, so the rollback path runs.

    Persisting writes the target slot's applied config and then its checksum
    sidecar next to it. A directory where the sidecar belongs makes the second
    write fail, for a target of any mode and without depending on timing. The
    target's own pre-start hook reads only the config file, which does not
    exist yet at that point, so the target still starts. Returns the path to
    remove afterward. The fault is harness-only; override it with
    MIGRATION_FAULT_CMD and MIGRATION_FAULT_CLEANUP_CMD."""
    custom = os.environ.get("MIGRATION_FAULT_CMD", "")
    if custom:
        ssh_cmd(custom)
        return ""
    name = applied_config_name(target, alternate_node_slot())
    path = f"/etc/unbounded/agent/{name}-applied-config.json.sha256"
    ssh_cmd(f"sudo mkdir -p {shlex.quote(path)}")
    return path


def clear_migration_target_fault(path: str) -> None:
    custom = os.environ.get("MIGRATION_FAULT_CLEANUP_CMD", "")
    if custom:
        ssh_cmd(custom)
    elif path:
        # The rollback removes the applied config and sidecar of the failed
        # target slot, which removes the empty directory standing in for it.
        ssh_cmd(f"sudo rmdir {shlex.quote(path)} 2>/dev/null || true")


def assert_rollback_ran(message: str, source: str, custom_fault: bool = False) -> None:
    """Assert a failed isolation change failed the way the test meant it to: the
    source was stopped, the failure happened, and the source was started again
    ("rolled back to <source>"). A failure before any change (preflight) says
    "was not changed" and proves nothing about rollback. With the default
    injected fault the failure is the persist step."""
    if not message:
        die("the failed isolation change carries no message")
    if f"rolled back to {source}" not in message:
        die(f"the isolation change failed without a rollback to {source}: {message!r}")
    if not custom_fault and "persist applied config" not in message:
        die(f"the isolation change did not fail at the injected fault (persisting the target): {message!r}")


def validate_change_rollback(node_config: NodeConfig, target: str) -> None:
    """Fail an in-place change after the source stopped and assert the failure
    is recorded with a rollback, nothing retries it, IsolationDrift reports
    ChangeFailed, no in-place journal is left, and that once the spec is set
    back the source mode is running again on a Node that registered itself."""
    source = applied_isolation()
    if expected_change_strategy(source, target) != "inplace":
        die(f"{source} -> {target} is not an in-place change; the rollback check needs one")
    previous = isolation_change_view()
    marker = isolation_node_marker()
    fault = inject_migration_target_fault(target)
    try:
        declare_isolation_spec(target)
        validate_change_pending(source, target, marker, previous)
        kubectl(["delete", "node", AGENT_MACHINE_NAME])
        change = wait_for_isolation_change(target, "Failed", previous)
    finally:
        clear_migration_target_fault(fault)
    assert_rollback_ran(change.get("message", ""), source, custom_fault=bool(os.environ.get("MIGRATION_FAULT_CMD")))
    validate_change_failed_condition(target, change)
    assert_no_automatic_retry(change)
    declare_isolation_spec(source)
    set_effective_isolation(source)
    wait_for_node()
    if applied_isolation() != source:
        die(f"rollback left the applied mode at {applied_isolation()!r}, expected {source!r}")
    validate_isolation_mode()
    validate_isolation_status()
    _wait_until(lambda: f"the in-place journal {IN_PLACE_JOURNAL} is still on the host"
                if present_on_host([IN_PLACE_JOURNAL]) else "", 120)
    node = json.loads(kubectl_capture(["get", "node", AGENT_MACHINE_NAME, "-o", "json"]))
    _assert_expected_node_config(node, node_config)
    validate_workload()
    log(f"Isolation change rollback to {source} PASSED")


def container_host_lacks_nspawn_runtime() -> bool:
    """Report whether the host has no machinectl, as a container host does until
    systemd-container is installed."""
    return ssh_capture_quiet("command -v machinectl").returncode != 0


def validate_change_needs_nspawn_runtime() -> None:
    """Assert a change to nspawn is refused before anything changes when the host
    lacks the nspawn runtime. Bootstrap installs it, an in-place change does
    not, so the migration preflight must stop it rather than let it stop the
    source, fail to start the target and roll back. The Node was deleted for
    the repave, so it registers itself again on the untouched source stack."""
    if not container_host_lacks_nspawn_runtime():
        log("The host already has the nspawn runtime; nothing to refuse")
        return
    source = applied_isolation()
    previous = isolation_change_view()
    marker = isolation_node_marker()
    declare_isolation_spec("nspawn")
    validate_change_pending(source, "nspawn", marker, previous)
    kubectl(["delete", "node", AGENT_MACHINE_NAME])
    change = wait_for_isolation_change("nspawn", "Failed", previous, timeout_secs=180)
    message = change.get("message", "")
    if "cannot run isolation mode nspawn" not in message or "machinectl" not in message:
        die(f"the change was refused for the wrong reason: {message!r}")
    if isolation_node_marker() != marker or applied_isolation() != source:
        die("a refused isolation change changed the node stack")
    validate_change_failed_condition("nspawn", change)
    declare_isolation_spec(source)
    wait_for_node()
    validate_isolation_status()
    log("A change to nspawn was refused before the node was touched: the nspawn runtime is missing")


def install_nspawn_runtime() -> None:
    """Install systemd-container on the host, the documented prerequisite for
    moving a container host to nspawn in place."""
    if not container_host_lacks_nspawn_runtime():
        return
    ssh_cmd("sudo DEBIAN_FRONTEND=noninteractive apt-get install -y systemd-container")
    if container_host_lacks_nspawn_runtime():
        die("machinectl is still missing after installing systemd-container")
    log("Installed systemd-container")


def restore_deleted_node() -> None:
    """Bring back a Node object that was deleted without a repave to follow: a
    NodeReboot restarts the node stack, and the kubelet registers the Node
    again."""
    name = f"e2e-restore-node-{int(time.time())}"
    run_quiet([KUBECTL, "delete", _machine_operation_resource(), name, "--ignore-not-found"], check=False)
    create_machine_operation(name, AGENT_MACHINE_NAME, "NodeReboot")
    wait_for_machine_operation_complete(name)
    wait_for_node()


def validate_same_mode_declaration() -> None:
    """Assert that declaring the mode the node already runs moves nothing and
    records no change, even across the repave a Node deletion triggers."""
    mode = applied_isolation()
    previous = isolation_change_view()
    marker = isolation_node_marker()
    declare_isolation_spec(mode)
    validate_isolation_status()
    kubectl(["delete", "node", AGENT_MACHINE_NAME])
    # With no drift the repave decides there is nothing to do, and the kubelet of
    # a running node does not create the deleted Node object again. Give the
    # repave time to decide, then bring the Node back with a NodeReboot.
    time.sleep(30)
    restore_deleted_node()
    if isolation_node_marker() != marker or applied_isolation() != mode:
        die("declaring the applied mode changed the node stack")
    if isolation_change_view() != previous:
        die(f"declaring the applied mode recorded a change: {isolation_change_view()} (was {previous})")
    validate_isolation_mode()
    validate_isolation_status()
    log(f"Declaring spec.isolation={mode} on a {mode} node moved nothing and recorded no change")


# ---------------------------------------------------------------------------
# isolation test plan steps (see designs/agent-isolation-modes-test-plan.md)
# ---------------------------------------------------------------------------
# The unbounded-agent preflight check that belongs to each mode.
PREFLIGHT_MODE_CHECKS = {
    "nspawn": "nspawn-runtime",
    "none": "none-backend",
    "container": "container-backend",
}
# Host paths the node stacks of different modes write; a failed in-place change
# must leave them as it found them (pkg/agent/confsnap.SharedPaths).
SHARED_CONFIG_PATHS = (
    "/etc/containerd",
    "/var/lib/kubelet/config.yaml",
    "/var/lib/kubelet/kubeconfig",
    "/var/lib/kubelet/pki",
    "/etc/kubernetes",
    "/etc/cni/net.d",
)


def _change_age_secs(change: dict[str, Any], now: float) -> float | None:
    """Return how long ago the change last transitioned, or None if unknown."""
    stamp = change.get("lastTransitionTime") or ""
    try:
        when = datetime.datetime.fromisoformat(stamp.replace("Z", "+00:00"))
    except ValueError:
        return None
    return now - when.timestamp()


def isolation_drift_expectation(spec_isolation: str, observed: str,
                                change: dict[str, Any] | None = None,
                                now: float | None = None) -> tuple[str, str]:
    """Return the IsolationDrift status and reason the machina controller sets
    for a Machine spec, the mode the agent reported and its status.isolationChange.
    An empty spec declares nothing. cmd/machina/internal/controller/isolation_conditions.go."""
    if not spec_isolation:
        return "False", "NoModeDeclared"
    if spec_isolation == observed:
        return "False", "AppliedModeMatches"
    if change and change.get("targetMode") == spec_isolation:
        if change.get("phase") == "Failed":
            return "True", failed_change_reason(change)
        if change.get("phase") == "InProgress":
            age = _change_age_secs(change, time.time() if now is None else now)
            if age is not None and age >= CHANGE_STALE_AFTER_SECS:
                return "True", "ChangeStale"
            return "True", "ChangeInProgress"
    return "True", "AppliedModeDiffers"


def machine_isolation_view() -> dict[str, Any]:
    """Return the Machine's spec.isolation, status.isolation,
    status.isolationChange and IsolationDrift condition."""
    machine = json.loads(kubectl_capture(["get", "machine", AGENT_MACHINE_NAME, "-o", "json"]))
    conditions = machine.get("status", {}).get("conditions", [])
    return {
        "spec": machine.get("spec", {}).get("isolation", ""),
        "observed": machine.get("status", {}).get("isolation", ""),
        "change": machine.get("status", {}).get("isolationChange") or {},
        "drift": next((c for c in conditions if c.get("type") == "IsolationDrift"), None),
    }


def validate_isolation_status() -> None:
    """Assert the daemon reported the applied mode in status.isolation
    and the controller's IsolationDrift condition agrees with spec.isolation."""
    mode = isolation_mode()
    deadline = time.monotonic() + 180
    problem = ""
    while True:
        view = machine_isolation_view()
        problem = ""
        if view["observed"] != mode:
            problem = f"status.isolation is {view['observed']!r}, expected {mode!r}"
        else:
            want_status, want_reason = isolation_drift_expectation(view["spec"], view["observed"], view["change"])
            drift = view["drift"]
            if drift is None:
                problem = "IsolationDrift condition is absent although the mode was reported"
            elif drift.get("status") != want_status or drift.get("reason") != want_reason:
                problem = (f"IsolationDrift is {drift.get('status')}/{drift.get('reason')}, "
                           f"expected {want_status}/{want_reason}")
        if not problem:
            break
        if time.monotonic() > deadline:
            die(problem)
        time.sleep(5)
    log(f"Machine reports isolation={view['observed']} (spec.isolation={view['spec'] or '<unset>'}, "
        f"IsolationDrift={view['drift'].get('status')}/{view['drift'].get('reason')})")


def reconcile_machine_isolation_spec() -> None:
    """Set the Machine's spec.isolation to the mode the node runs, as an operator
    does to withdraw a change it declared, and assert IsolationDrift clears."""
    mode = isolation_mode()
    declare_isolation_spec(mode)
    validate_isolation_status()
    view = machine_isolation_view()
    if view["spec"] != mode or (view["drift"] or {}).get("status") != "False":
        die(f"IsolationDrift did not clear after spec.isolation={mode}: {view}")
    log(f"IsolationDrift cleared with spec.isolation={mode}")


def declare_isolation_mismatch() -> None:
    """Declare a mode other than the applied one, as an operator who plans a
    change does, and assert IsolationDrift turns True with AppliedModeDiffers
    while nothing moves. It is the state between the edit and the next repave."""
    applied = isolation_mode()
    other = other_isolation_mode(applied)
    marker = isolation_node_marker()
    declare_isolation_spec(other)
    validate_isolation_status()
    view = machine_isolation_view()
    drift = view["drift"] or {}
    if view["spec"] != other or drift.get("status") != "True" or drift.get("reason") != "AppliedModeDiffers":
        die(f"IsolationDrift did not turn True with spec.isolation={other} and {applied} applied: {view}")
    if isolation_node_marker() != marker:
        die("declaring a mode moved the node")
    log(f"IsolationDrift is True with spec.isolation={other} and {applied} applied; nothing moved")


def parse_preflight_report(text: str) -> dict[str, Any]:
    """Parse `unbounded-agent preflight --output json`. Warnings the agent
    prints before the JSON document are skipped."""
    start = text.find("{")
    if start < 0:
        die(f"preflight produced no JSON document: {text[:200]!r}")
    return json.loads(text[start:])


def validate_isolation_preflight() -> None:
    """Run the agent preflight on the installed host with --isolation set to the
    mode under test.

    On a host whose installation is complete and unchanged the command
    short-circuits to an empty report (cmd preflight.go, AlreadyComplete): it
    must still exit 0 and print a valid JSON document. The mode's own check
    only runs before an install, so it is asserted against the report the
    bootstrap saved, when that bootstrap ran in the mode under test. A report
    that does carry checks is validated in full."""
    mode = isolation_mode()
    # The installed host keeps its configuration as the applied config of the
    # running slot, not in a config file.
    configs = applied_config_files()
    if not configs:
        die("no applied config found on the host to run preflight against")
    result = ssh_capture_quiet(
        f"sudo {DAEMON_BINARY} preflight --config {configs[0]} --isolation {mode} --output json"
    )
    if result.returncode != 0 and not result.stdout.strip():
        die(f"preflight --isolation {mode} exited {result.returncode} with no report: "
            f"stderr {result.stderr.strip()[-600:]!r}")
    report = parse_preflight_report(result.stdout)
    if not report.get("checks"):
        log(f"Preflight on the installed {mode} host short-circuited to an empty report "
            f"(installation already complete, exit {result.returncode})")
        if result.returncode != 0:
            die(f"preflight --isolation {mode} on an installed host exited {result.returncode}: "
                f"{result.stderr.strip()[-600:]!r}")
        assert_bootstrap_preflight_mode_check(mode)
        return
    check_isolation_preflight_report(mode, report)


def assert_bootstrap_preflight_mode_check(mode: str) -> str:
    """Assert the preflight report saved by the bootstrap ran the mode's own
    check, when the bootstrap ran in the mode under test (a node that was
    migrated here was bootstrapped in another mode, which says nothing).

    Returns "" when the assertion ran, and otherwise the reason it was skipped,
    which is also reported as a SKIPPED warning so a skipped check never reads
    as a passed one."""
    saved = VM_DIR / "unbounded-agent-preflight.json"
    if not saved.exists():
        reason = "no bootstrap preflight report was saved"
        warn(f"SKIPPED the {mode} preflight mode check: {reason}")
        return reason
    report = parse_preflight_report(saved.read_text())
    started_mode = os.environ.get("ISOLATION_MODE") or "nspawn"
    if started_mode != mode:
        reason = f"the bootstrap ran in {started_mode}, not {mode}, so its report says nothing about {mode}"
        warn(f"SKIPPED the {mode} preflight mode check: {reason}")
        return reason
    check_isolation_preflight_report(mode, report)
    return ""


def check_isolation_preflight_report(mode: str, report: dict[str, Any]) -> None:
    names = {check.get("name"): check for check in report.get("checks", [])}
    want = PREFLIGHT_MODE_CHECKS[mode]
    if want not in names:
        die(f"preflight --isolation {mode} did not run the {want} check; ran {sorted(names)}")
    for other_mode, other in PREFLIGHT_MODE_CHECKS.items():
        if other_mode != mode and other in names:
            die(f"preflight --isolation {mode} ran the {other} check of mode {other_mode}")
    for name, check in sorted(names.items()):
        log(f"preflight {name}: {check.get('severity')} {check.get('message', '')}")
    mode_check = names[want]
    if mode_check.get("severity") == "error":
        die(f"{want} check failed on a running {mode} host: {mode_check.get('message')}")
    log(f"Preflight ran the {want} check for {mode} (status {report.get('status')})")


def shared_config_digest_script() -> str:
    """Return the shell script that prints a sha256 (or a link target) for every
    file under the shared configuration paths. The kubelet rotates its client
    certificate on its own schedule (kubelet-client-<timestamp>.pem and the
    kubelet-client-current.pem link), so those are left out; a rotation during
    a test is not a configuration change."""
    return ("for p in " + " ".join(SHARED_CONFIG_PATHS) + "; do "
            "[ -e \"$p\" ] || [ -L \"$p\" ] || continue; "
            "find \"$p\" -xdev \\( -type f -o -type l \\) ! -name 'kubelet-client-*.pem' | sort | "
            "while read -r f; do "
            "if [ -L \"$f\" ]; then echo \"link $(readlink \"$f\") $f\"; "
            "else echo \"$(sha256sum \"$f\" | cut -d' ' -f1) $f\"; fi; done; done")


def parse_digest(out: str) -> dict[str, str]:
    """Parse the output of the digest script into {path: value}."""
    digest: dict[str, str] = {}
    for line in out.splitlines():
        value, _, path = line.rpartition(" ")
        if path:
            digest[path] = value
    return digest


def shared_config_digest() -> dict[str, str]:
    """Return a sha256 for every file under the shared configuration paths on
    the VM, plus link targets, keyed by path."""
    return parse_digest(ssh_capture(f"sudo sh -c {shlex.quote(shared_config_digest_script())}"))


def digest_differences(before: dict[str, str], after: dict[str, str]) -> list[str]:
    """Describe how two shared_config_digest results differ."""
    changes = []
    for path in sorted(before.keys() | after.keys()):
        if path not in after:
            changes.append(f"removed {path}")
        elif path not in before:
            changes.append(f"added {path}")
        elif before[path] != after[path]:
            changes.append(f"changed {path}")
    return changes


def validate_change_rollback_config(node_config: NodeConfig) -> None:
    """Fail an in-place change, then assert the shared host configuration is
    byte for byte what it was before the change started."""
    source = applied_isolation()
    if source not in ("nspawn", "container"):
        # In place is nspawn <-> container only (migrate.Plan). From any other
        # mode the change is a reprovision, the in-place rollback never runs and
        # the comparison below would pass trivially.
        die(f"the shared-configuration rollback check needs an nspawn or container source, not {source}; "
            "run it with ISOLATION_MODE=container")
    before = shared_config_digest()
    if not before:
        die(f"no shared configuration files found on the host before the change; a {source} host "
            "may keep none at these paths (nspawn keeps its configuration inside the machine), so run "
            "this step with ISOLATION_MODE=container")
    # In place is nspawn <-> container only; fail the move to the other one.
    validate_change_rollback(node_config, "nspawn" if source == "container" else "container")
    changes = digest_differences(before, shared_config_digest())
    if changes:
        die("rollback left the shared configuration different: " + "; ".join(changes[:20]))
    log(f"Rollback restored all {len(before)} shared configuration files")


def collect_isolation_evidence() -> None:
    """Print one JSON document describing the mode state of the VM and the
    Machine, for the test plan report. Every query is best effort."""
    evidence: dict[str, Any] = {"isolation_mode_under_test": isolation_mode()}

    def attempt(name: str, fn: Callable[[], Any]) -> None:
        try:
            evidence[name] = fn()
        except SystemExit:
            evidence[name] = {"error": "query failed"}
        except Exception as exc:  # noqa: BLE001 - evidence must never fail the run
            evidence[name] = {"error": str(exc)}

    def run_ssh(command: str) -> str:
        result = ssh_capture_quiet(command)
        return result.stdout.strip() if result.returncode == 0 else f"exit {result.returncode}"

    attempt("machine", lambda: {k: v for k, v in machine_isolation_view().items()})
    attempt("applied_isolation", lambda: [
        {"file": f, "isolation": parse_applied_isolation(ssh_capture(f"sudo cat {f}"))}
        for f in applied_config_files()])
    attempt("node_stack_units", lambda: run_ssh(
        "sudo systemctl list-units --no-legend --all "
        "'unbounded-*.service' 'systemd-nspawn@*.service'"))
    attempt("none_current_version", none_current_version)
    attempt("machinectl", lambda: run_ssh("sudo machinectl list --no-legend"))
    attempt("runc_containers", lambda: run_ssh(f"sudo sh -c '[ -x {CONTAINER_RUNC} ] && {CONTAINER_RUNC} list -q'"))
    attempt("agent_daemon", lambda: run_ssh("sudo systemctl is-active unbounded-agent-daemon.service"))
    attempt("agent_version", lambda: run_ssh(f"sudo {DAEMON_BINARY} version"))
    attempt("host_boot_id", lambda: run_ssh("cat /proc/sys/kernel/random/boot_id"))
    attempt("node", lambda: kubectl_capture(["get", "node", AGENT_MACHINE_NAME, "-o", "wide", "--no-headers"]).strip())
    print("ISOLATION_EVIDENCE " + json.dumps(evidence, sort_keys=True), flush=True)


# ---------------------------------------------------------------------------
# collect-logs
# ---------------------------------------------------------------------------
def _write_command_log(path: Path, args: list[str]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w") as out:
        try:
            subprocess.run(args, stdout=out, stderr=subprocess.STDOUT, check=False, timeout=15)
        except subprocess.TimeoutExpired:
            out.write("\nDiagnostic command timed out after 15s\n")


def _collect_one_vm_logs(logs_dir: Path, vm_name: str, vm_ip: str, vm_dir: Path, prefix: str) -> None:
    if (vm_dir / "retired").exists():
        return
    serial_log = vm_dir / f"{vm_name}.log"
    if serial_log.exists():
        shutil.copyfile(serial_log, logs_dir / f"{prefix}vm-serial.log")

    ssh_opts = [
        "-o", "StrictHostKeyChecking=no",
        "-o", "UserKnownHostsFile=/dev/null",
        "-o", "ConnectTimeout=5",
        "-i", str(vm_dir / "ssh" / "id_ed25519"),
    ]
    ssh_target = f"{VM_SSH_USER}@{vm_ip}"

    try:
        probe = subprocess.run(["ssh", *ssh_opts, ssh_target, "true"], capture_output=True, timeout=10)
    except subprocess.TimeoutExpired:
        return
    if probe.returncode != 0:
        return

    for name in ("unbounded-agent-preflight.txt", "unbounded-agent-preflight.json"):
        src = vm_dir / name
        if src.exists():
            shutil.copyfile(src, logs_dir / f"{prefix}{name}")

    for name in ("unbounded-agent-preflight.txt", "unbounded-agent-preflight.json"):
        try:
            result = subprocess.run(
                ["scp", *ssh_opts, f"{ssh_target}:/tmp/{name}", str(logs_dir / f"{prefix}{name}")],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False, timeout=15,
            )
        except subprocess.TimeoutExpired:
            continue
        if result.returncode == 0:
            diag(f"Collected {name} from VM")

    def ssh_log(name: str, command: str) -> None:
        _write_command_log(logs_dir / f"{prefix}{name}", ["ssh", *ssh_opts, ssh_target, command])

    ssh_log("vm-journal.log", "sudo journalctl --no-pager -l")

    if host_image().provisioning == "ignition":
        # No cloud-init to report on. Ignition records what it did in the
        # journal, which is already collected above, and asking anyway leaves
        # three empty files that read as a host where cloud-init failed.
        ssh_log("vm-ignition.log", "sudo journalctl -u ignition-\\* --no-pager -l")
    else:
        ssh_log("vm-cloud-init.log", "sudo cat /var/log/cloud-init.log")
        ssh_log("vm-cloud-init-output.log", "sudo cat /var/log/cloud-init-output.log")
        ssh_log("vm-cloud-init-status.json", "sudo cloud-init status --format json")

    ssh_log("vm-unbounded-agent.log", "sudo journalctl -u unbounded-agent --no-pager -l")
    ssh_log("vm-unbounded-agent-daemon.log", "sudo journalctl -u unbounded-agent-daemon --no-pager -l")
    ssh_log("vm-systemd-machined.log", "sudo journalctl -u systemd-machined --no-pager -l")
    ssh_log("vm-machines.txt", "sudo machinectl list --no-pager")
    ssh_log("vm-nspawn-locks.txt", "sudo ls -la /run/systemd/nspawn/locks 2>&1 || true")
    ssh_log("vm-lslocks.txt", "sudo lslocks || true")
    ssh_log("vm-selinux-avc.txt", "sudo ausearch -m AVC,USER_AVC -ts recent 2>&1 || true")
    for machine in NSPAWN_MACHINE_NAMES:
        ssh_log(f"nspawn-{machine}-journal.log", f"sudo journalctl -M {machine} --no-pager -l")
        ssh_log(f"nspawn-{machine}-kubelet.log", f"sudo journalctl -M {machine} -u kubelet --no-pager -l")
        ssh_log(f"nspawn-{machine}-containerd.log", f"sudo journalctl -M {machine} -u containerd --no-pager -l")
        ssh_log(f"vm-machine-{machine}-status.txt", f"sudo machinectl status {machine} --no-pager")
        ssh_log(f"vm-machine-{machine}-service-status.txt", f"sudo systemctl status systemd-nspawn@{machine}.service --no-pager")
        ssh_log(f"vm-machine-{machine}-mounts.txt", f"sudo findmnt -R /var/lib/machines/{machine} 2>&1 || true")
        ssh_log(f"vm-machine-{machine}-rootfs.txt", f"sudo ls -la /var/lib/machines/{machine} 2>&1 || true")
        ssh_log(
            f"nspawn-{machine}-units.txt",
            machine_shell_command(machine, "systemctl list-units --no-pager"),
        )


def collect_logs() -> None:
    """Collect VM and cluster diagnostics into the logs directory."""
    logs_dir = LOGS_DIR
    logs_dir.mkdir(parents=True, exist_ok=True)

    if os.environ.get("COLLECT_NODE_CONFIG_LOGS", "").lower() == "true":
        for index, cfg in enumerate(discover_node_configs()):
            env = scenario_env(cfg, index)
            prefix = f"{_safe_name(cfg.name)}-"
            _collect_one_vm_logs(
                logs_dir,
                env["VM_NAME"],
                env["VM_IP"],
                Path(env["VM_DIR"]),
                prefix,
            )
    else:
        _collect_one_vm_logs(logs_dir, VM_NAME, VM_IP, VM_DIR, "")

    _write_command_log(logs_dir / "nodes.txt", [KUBECTL, "get", "nodes", "-o", "wide"])
    _write_command_log(logs_dir / "nodes-describe.txt", [KUBECTL, "describe", "nodes"])
    _write_command_log(logs_dir / "pods.txt", [KUBECTL, "get", "pods", "-A", "-o", "wide"])
    _write_command_log(logs_dir / "events.txt", [KUBECTL, "get", "events", "-A", "--sort-by=.lastTimestamp"])
    _write_command_log(logs_dir / "machina-controller.log", [KUBECTL, "logs", "-n", UNBOUNDED_NS, "--all-containers", "--prefix", "-l", "app=machina-controller"])
    _write_command_log(logs_dir / "machina-controller-previous.log", [KUBECTL, "logs", "-n", UNBOUNDED_NS, "--all-containers", "--prefix", "--previous", "-l", "app=machina-controller"])
    _write_command_log(logs_dir / "unbounded-net-controller.log", [KUBECTL, "logs", "-n", UNBOUNDED_NS, "--all-containers", "--prefix", "-l", "app.kubernetes.io/name=unbounded-net-controller"])
    _write_command_log(logs_dir / "unbounded-net-controller-previous.log", [KUBECTL, "logs", "-n", UNBOUNDED_NS, "--all-containers", "--prefix", "--previous", "-l", "app.kubernetes.io/name=unbounded-net-controller"])
    _write_command_log(logs_dir / "kindnet.log", [KUBECTL, "logs", "-n", "kube-system", "--all-containers", "--prefix", "-l", "app=kindnet"])
    _write_command_log(logs_dir / "kindnet-previous.log", [KUBECTL, "logs", "-n", "kube-system", "--all-containers", "--prefix", "--previous", "-l", "app=kindnet"])
    _write_command_log(logs_dir / "machines.txt", [KUBECTL, "get", "machines", "-o", "wide"])
    _write_command_log(logs_dir / "machines-full.yaml", [KUBECTL, "get", "machines", "-o", "yaml"])
    _write_command_log(logs_dir / "machineconfigurations.txt", [KUBECTL, "get", "machineconfigurations", "-o", "wide"])
    _write_command_log(logs_dir / "machineconfigurations-full.yaml", [KUBECTL, "get", "machineconfigurations", "-o", "yaml"])
    _write_command_log(logs_dir / "machineconfigurationversions.txt", [KUBECTL, "get", "machineconfigurationversions", "-o", "wide"])
    _write_command_log(logs_dir / "machineconfigurationversions-full.yaml", [KUBECTL, "get", "machineconfigurationversions", "-o", "yaml"])
    _write_command_log(logs_dir / "machineoperations.txt", [KUBECTL, "get", "machineoperations", "-o", "wide"])
    _write_command_log(logs_dir / "machineoperations-full.yaml", [KUBECTL, "get", "machineoperations", "-o", "yaml"])
    _write_command_log(logs_dir / "kind-kubelet.log", ["docker", "exec", KIND_CONTAINER, "journalctl", "-u", "kubelet", "--no-pager", "-l"])
    try:
        kube_apiserver = subprocess.run(
            ["docker", "exec", KIND_CONTAINER, "crictl", "ps", "-a", "--name", "kube-apiserver", "-q"],
            capture_output=True, text=True, check=False, timeout=15,
        )
    except subprocess.TimeoutExpired:
        kube_apiserver = subprocess.CompletedProcess([], 1, "", "timed out")
    apiserver_id = kube_apiserver.stdout.splitlines()[0] if kube_apiserver.stdout.splitlines() else ""
    if apiserver_id:
        _write_command_log(logs_dir / "kube-apiserver.log", ["docker", "exec", KIND_CONTAINER, "crictl", "logs", apiserver_id])
    _write_command_log(logs_dir / "clusterrolebindings.txt", [KUBECTL, "get", "clusterrolebindings", "-o", "wide"])
    _write_command_log(logs_dir / "clusterrolebindings-full.yaml", [KUBECTL, "get", "clusterrolebindings", "-o", "yaml"])
    _write_command_log(logs_dir / "csrs.txt", [KUBECTL, "get", "csr", "-o", "wide"])
    _write_command_log(logs_dir / "csrs-describe.txt", [KUBECTL, "describe", "csr"])
    _write_command_log(
        logs_dir / "bootstrap-tokens.txt",
        [KUBECTL, "get", "secrets", "-n", "kube-system", "-l", "kubernetes.io/legacy-token-last-used", "-o", "wide"],
    )
    _write_command_log(
        logs_dir / "bootstrap-token-secrets.yaml",
        [KUBECTL, "get", "secrets", "-n", "kube-system", "--field-selector", "type=bootstrap.kubernetes.io/token", "-o", "yaml"],
    )
    _write_command_log(logs_dir / "workload-pods-describe.txt", [KUBECTL, "describe", "pods", "-n", TEST_NS])
    _write_command_log(logs_dir / "workload-hello.log", [KUBECTL, "logs", "-n", TEST_NS, "--all-containers", "--prefix", "-l", "app=e2e-hello"])
    _write_command_log(logs_dir / "workload-dns.log", [KUBECTL, "logs", "-n", TEST_NS, "--all-containers", "--prefix", "-l", "app=e2e-dns-test"])


# ---------------------------------------------------------------------------
# cleanup
# ---------------------------------------------------------------------------
def cleanup() -> None:
    """Tear down VM, networking, and Kind cluster."""

    # Remove blocked-network rules while local infrastructure containers still
    # exist, so rule reconstruction can include their current IPs.
    unblock_all_external_network_rules()

    if shutil.which(CONTAINER_ENGINE):
        run_quiet([CONTAINER_ENGINE, "rm", "-f", LOCAL_ARTIFACT_REGISTRY_NAME], check=False)

    # Stop QEMU VM
    _stop_qemu()
    if os.environ.get("COLLECT_NODE_CONFIG_LOGS", "").lower() == "true" or (VM_DIR / "node-config-scenarios").exists():
        for index, cfg in enumerate(discover_node_configs()):
            env = scenario_env(cfg, index)
            _stop_qemu_by_pid_file(Path(env["VM_DIR"]) / f"{env['VM_NAME']}.pid", env["VM_NAME"])

    # Remove networking
    log("Cleaning up networking...")
    unblock_all_external_network_rules()
    run_quiet(["sudo", "ip", "link", "del", TAP_NAME], check=False)
    if (VM_DIR / "node-config-scenarios").exists():
        for index, _cfg in enumerate(discover_node_configs()):
            run_quiet(["sudo", "ip", "link", "del", f"tap-e2e-{index}"], check=False)
    run_quiet(["sudo", "ip", "link", "del", BRIDGE_NAME], check=False)

    # Remove iptables/nftables forwarding rules (best-effort).
    # Rules may have been inserted via legacy iptables (into FORWARD) or
    # via native nft (into the nftables DOCKER-USER chain). We attempt
    # removal from both paths since we don't know which was used.
    for rule in [
        ["sudo", "iptables", "-D", "FORWARD", "-i", BRIDGE_NAME, "-j", "ACCEPT"],
        ["sudo", "iptables", "-D", "FORWARD", "-o", BRIDGE_NAME, "-j", "ACCEPT"],
        ["sudo", "iptables", "-t", "raw", "-D", "PREROUTING", "-i", BRIDGE_NAME, "-j", "ACCEPT"],
        ["sudo", "iptables", "-t", "nat", "-D", "POSTROUTING",
         "-s", f"{VM_SUBNET}.0/24", "!", "-d", f"{VM_SUBNET}.0/24", "-j", "MASQUERADE"],
    ]:
        run_quiet(rule, check=False)

    # On nftables-managed Docker (Fedora, Arch, etc.) rules were inserted
    # directly via nft into ip filter DOCKER-USER. Remove them by handle.
    if shutil.which("nft"):
        try:
            out = subprocess.run(
                ["sudo", "nft", "-a", "list", "chain", "ip", "filter", "DOCKER-USER"],
                capture_output=True, text=True,
            )
            if out.returncode == 0:
                for line in out.stdout.splitlines():
                    if BRIDGE_NAME in line and "handle" in line:
                        handle = line.strip().split()[-1]
                        run_quiet(["sudo", "nft", "delete", "rule", "ip",
                                   "filter", "DOCKER-USER", "handle", handle],
                                  check=False)
        except Exception:
            pass  # best-effort

    # Delete Kind cluster
    if shutil.which("kind"):
        log(f"Deleting Kind cluster '{KIND_CLUSTER_NAME}'...")
        run_quiet(["kind", "delete", "cluster", "--name", KIND_CLUSTER_NAME], check=False)

    # Remove VM artifacts
    if VM_DIR.exists():
        log(f"Removing VM artifacts: {VM_DIR}")
        shutil.rmtree(VM_DIR, ignore_errors=True)

    log("Cleanup complete")


# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------
def configure_kind_kube_proxy() -> None:
    """Use an API address reachable from the external guest."""
    cm = json.loads(kubectl_capture(["-n", "kube-system", "get", "configmap", "kube-proxy", "-o", "json"]))
    address = capture(["docker", "inspect", KIND_CONTAINER, "--format", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}"])
    updated, count = re.subn(r"(?m)^(\s*server:)\s*\S+", rf"\g<1> https://{address}:6443", cm["data"]["kubeconfig.conf"])
    if count != 1 or not address:
        die("expected one kube-proxy API endpoint and a control-plane IP")
    if updated != cm["data"]["kubeconfig.conf"]:
        kubectl(["-n", "kube-system", "patch", "configmap", "kube-proxy", "--type=merge", "-p", json.dumps({"data": {"kubeconfig.conf": updated}})])
        kubectl(["-n", "kube-system", "rollout", "restart", "daemonset/kube-proxy"])
    kubectl(["-n", "kube-system", "rollout", "status", "daemonset/kube-proxy", "--timeout=120s"])


def reboot_host_and_wait() -> str:
    deadline = time.monotonic() + 300
    before = bounded_ssh("cat /proc/sys/kernel/random/boot_id", deadline, check=True).stdout.strip()
    if not before:
        die("could not identify host before reboot")
    result = bounded_ssh("sudo systemctl --no-block reboot", deadline)
    if result.returncode not in (0, 255):
        die(f"host reboot command failed: {result.stderr.strip()}")
    while time.monotonic() < deadline:
        time.sleep(5)
        if time.monotonic() >= deadline:
            break
        result = bounded_ssh("cat /proc/sys/kernel/random/boot_id", deadline)
        if result.returncode == 0 and result.stdout.strip() and result.stdout.strip() != before:
            return result.stdout.strip()
    die("host did not return with a new boot ID within 300s")


INSTALL_RECORD = "/var/lib/unbounded/agent/install-state.json"


def install_record_stamp(deadline: float) -> str:
    """Identify the install record's current contents. Every write replaces the
    file, so the inode changes even within one second."""
    return bounded_ssh(f"sudo stat -c '%i %Y' {INSTALL_RECORD}", deadline, check=True).stdout.strip()


def ignition_reboot_problems(state: str, restarts: str, journal: str,
                             record_before: str, record_after: str) -> list[str]:
    """What the first-boot unit did on a reboot that it should not have.

    The unit runs start on every boot. On a healthy host that only verifies:
    it must not fail and retry, repair the daemon, or rewrite the record.
    """
    problems = []
    if state != "active":
        problems.append(f"ActiveState={state or 'unknown'}")
    if restarts != "0":
        problems.append(f"NRestarts={restarts or 'unknown'}")
    # Logged by activateDaemonUnit in cmd/agent/internal/daemon/lifecycle.go.
    if "daemon unit started" in journal:
        problems.append("start repaired the daemon")
    if record_after != record_before:
        problems.append("the install record was rewritten")
    return problems


def validate_ignition_reboot(record_before: str, deadline: float) -> None:
    unit = IGNITION_BOOTSTRAP_UNIT
    state = settled_bootstrap_unit(deadline)
    journal = bounded_ssh(f"sudo journalctl -b -u {unit} --no-pager", deadline).stdout
    problems = ignition_reboot_problems(state.get("ActiveState", ""), state.get("NRestarts", ""), journal,
                                        record_before, install_record_stamp(deadline))
    if problems:
        log(journal)
        die(f"{unit} after a reboot: " + "; ".join(problems))
    log(f"{unit} verified the host after the reboot without repairing it")


def validate_host_reboot() -> None:
    """Require fresh host/node identity and networking without repairing components."""
    previous = node_boot_id(AGENT_MACHINE_NAME)
    if not previous:
        die("node boot identity is absent before host reboot")
    ignition = host_image().provisioning == "ignition"
    record_before = install_record_stamp(time.monotonic() + 30) if ignition else ""
    reboot_host_and_wait()
    deadline = time.monotonic() + 300
    while time.monotonic() < deadline:
        result = subprocess.run([KUBECTL, "get", "node", AGENT_MACHINE_NAME, "-o", "json"], capture_output=True, text=True, timeout=15)
        if result.returncode == 0:
            node = json.loads(result.stdout)
            boot = node.get("status", {}).get("nodeInfo", {}).get("bootID")
            ready = any(c.get("type") == "Ready" and c.get("status") == "True" for c in node.get("status", {}).get("conditions", []))
            if boot and boot != previous and ready:
                bounded_ssh("systemctl is-active unbounded-agent-daemon.service", deadline, check=True)
                if ignition:
                    # Its own deadline, rather than what the node's return left
                    # of the reboot's.
                    validate_ignition_reboot(record_before, time.monotonic() + 300)
                validate_workload()
                log("Host reboot and fresh workload/DNS passed without component repair")
                return
        time.sleep(5)
    dump_node_stack_diagnostics()
    die("node did not return Ready with a fresh boot identity after host reboot")


def reinstall_agent(node_config: NodeConfig) -> None:
    before = bounded_ssh("cat /proc/sys/kernel/random/boot_id", time.monotonic() + 15, check=True).stdout.strip()
    run_agent(node_config, reinstall=True)
    after = bounded_ssh("cat /proc/sys/kernel/random/boot_id", time.monotonic() + 15, check=True).stdout.strip()
    if not before or after != before:
        die("same-disk reinstall changed host boot identity")


def validate_bootstrap_repair() -> None:
    """Repair after ordinary repave using the original input and installed agent."""
    script = textwrap.dedent(r"""
        set -eu
        test ! -e /etc/unbounded/agent/kube1-applied-config.json
        test -f /etc/unbounded/agent/kube2-applied-config.json
        before=$(sha256sum /etc/unbounded/agent/kube2-applied-config.json)
        node_pid=$(systemctl show systemd-nspawn@kube2.service --property=MainPID --value)
        test "$node_pid" -gt 0
        cp @DAEMON_BINARY_CURRENT@ /tmp/p6-repair-agent
        chmod 0755 /tmp/p6-repair-agent
        python3 - <<'PY'
        from pathlib import Path
        script = Path('/tmp/bootstrap.sh').read_text()
        marker = "<<'AGENT_CONFIG_EOF'\n"
        if marker not in script:
            raise SystemExit('original bootstrap config not found')
        config = script.split(marker, 1)[1].split('\nAGENT_CONFIG_EOF', 1)[0]
        Path('/tmp/p6-original-config.json').write_text(config)
        Path('/tmp/p6-original-config.json').chmod(0o600)
        PY
        systemctl stop unbounded-agent-daemon.service
        rm /etc/systemd/system/unbounded-agent-daemon.service
        systemctl daemon-reload
        export UNBOUNDED_AGENT_CONFIG_FILE=/tmp/p6-original-config.json
        /tmp/p6-repair-agent preflight --output json
        /tmp/p6-repair-agent start
        test "$before" = "$(sha256sum /etc/unbounded/agent/kube2-applied-config.json)"
        test ! -e /etc/unbounded/agent/kube1-applied-config.json
        test "$node_pid" = "$(systemctl show systemd-nspawn@kube2.service --property=MainPID --value)"
        grep -q '"phase": "complete"' /var/lib/unbounded/agent/install-state.json
        systemctl is-active unbounded-agent-daemon.service
    """).replace("@DAEMON_BINARY_CURRENT@", DAEMON_BINARY_CURRENT)
    bounded_ssh("sudo bash -c " + shlex.quote(script), time.monotonic() + 180, check=True)
    validate_workload()
    log("Completed-install repair preserved the repaved slot and workload")


SUITES: dict[str, list[str]] = {
    "setup": ["configure-kind-kube-proxy", "install-machine-crd", "deploy-unbounded-net-controller",
              "start-machina-controller", "validate-machina-controller", "validate-controllers-healthy"],
    "lifecycle": ["run-agent", "wait-for-node", "validate-host-root", "validate-host-nspawn-distro", "validate-controllers-healthy",
                  "validate-node-config", "dump-persisted-agent-config", "validate-kube-proxy", "validate-machine-cr-created",
                  "validate-node-reboot-operation", "validate-host-agent-upgrade", "validate-agent-upgrade-operation",
                  "validate-agent-upgrade-rollback", "validate-workload", "validate-host-reboot", "reset-agent",
                  "delete-machine-cr", "ensure-kind-bridge", "reinstall-agent", "wait-for-node", "validate-host-root",
                  "validate-host-nspawn-distro",
                  "validate-controllers-healthy", "dump-persisted-agent-config", "validate-kube-proxy", "validate-machine-cr-created",
                  "validate-node-reboot-operation", "validate-workload", "validate-node-repave-upgrade"],
    "configuration": ["validate-node-configs"],
    "ssh-registration": ["run-ssh-registration"],
    "fresh-bootstrap": ["run-agent", "wait-for-node", "validate-workload"],
    # A host installed before the host root, linked and then moved; see README.
    # Files staged beside the host root before the install must survive each
    # change to it.
    "migration": ["stage-host-files", "run-legacy-agent", "wait-for-node", "validate-agent-upgrade-from-legacy",
                  "validate-host-root-linked", "validate-host-staged-files", "validate-host-reboot",
                  "validate-host-root-linked", "validate-agent-downgrade-to-legacy",
                  "validate-agent-upgrade-from-legacy", "validate-host-root-linked",
                  "validate-agent-upgrade-operation", "validate-host-root-moved", "validate-host-staged-files",
                  "validate-host-reboot", "validate-host-root", "reset-agent", "validate-host-staged-files"],
    "bootstrap-recovery": ["run-agent-recovery", "wait-for-node", "validate-workload",
                           "validate-node-repave-upgrade", "validate-bootstrap-repair"],
    # The isolation test plan suites. Run with ISOLATION_MODE unset (nspawn by
    # default, no --isolation flag), nspawn, none or container; the suite is the
    # same for every mode. Every agent and host operation that applies to a
    # node stack: join, status, preflight, exec/logs, soft reboot (NodeReboot),
    # host-driven and operation-driven AgentUpgrade with rollback, repave, host
    # reboot, AgentReset, reinstall on the same disk. In none, a
    # configuration-only repave must also put every pod in the new Node's pod
    # CIDR, and survive the daemon being killed in the middle of it.
    "isolation-operations": [
        "run-agent", "wait-for-node", "validate-isolation-mode", "validate-host-root",
        "validate-controllers-healthy", "validate-node-config", "dump-persisted-agent-config",
        "validate-kube-proxy", "validate-machine-cr-created", "validate-isolation-status",
        "validate-isolation-preflight", "validate-isolation-exec-logs", "validate-workload",
        "validate-isolation-soft-reboot", "validate-host-agent-upgrade", "validate-agent-upgrade-operation",
        "validate-agent-upgrade-rollback", "validate-workload", "validate-node-repave-upgrade",
        "validate-workload", "validate-none-repave-pod-cidr", "validate-none-repave-daemon-kill",
        "validate-host-reboot", "validate-isolation-mode", "validate-isolation-status",
        "reset-agent", "delete-machine-cr", "ensure-kind-bridge", "reinstall-agent", "wait-for-node",
        "validate-isolation-mode", "validate-isolation-exec-logs", "validate-workload",
    ],
    # `unbounded-agent reset` run on the host, without the control plane,
    # removes the node stack of the mode, the agent's files and any reprovision
    # handoff. Run with ISOLATION_MODE unset, nspawn, none or container.
    "isolation-reset": [
        "run-agent", "wait-for-node", "validate-isolation-mode", "validate-workload",
        "reset-agent-on-host",
    ],
    # The same reset on a node that reached its mode by a reprovision, which
    # staged a handoff (a unit, a copy of the agent and a configuration with the
    # bootstrap token): none of it may be left afterward.
    "isolation-reset-after-reprovision": [
        "run-agent", "wait-for-node", "validate-isolation-mode", "change-to-none",
        "validate-no-reprovision-handoff", "reset-agent-on-host",
    ],
    # Every ordered pair of modes: nspawn -> container (in place), container ->
    # none and none -> container (reprovision), container -> nspawn (in place),
    # nspawn -> none and none -> nspawn (reprovision). A reprovision runs with
    # the allow-reprovision opt-in set. The strategy follows from the pair; each
    # change asserts the one status.isolationChange records. The last two stops
    # (none, then nspawn) also check that the changed node still behaves: a
    # soft reboot, a host reboot, a workload and, in none, the preflight. Every
    # change, in place or not, is followed by a check that no reprovision
    # handoff is left. The suite bootstraps with --experimental-container-isolation
    # (CONTAINER_OPT_IN_SUITES), so it runs with ISOLATION_MODE unset.
    "isolation-matrix": [
        "run-agent", "wait-for-node", "validate-isolation-mode", "validate-workload",
        "change-to-container", "validate-isolation-status", "validate-isolation-exec-logs",
        "validate-no-reprovision-handoff",
        "change-to-none", "validate-isolation-status", "validate-isolation-exec-logs",
        "validate-no-reprovision-handoff",
        "change-to-container", "validate-isolation-status", "validate-isolation-exec-logs",
        "validate-no-reprovision-handoff",
        "change-to-nspawn", "validate-isolation-status", "validate-isolation-exec-logs",
        "validate-no-reprovision-handoff",
        "change-to-none", "validate-isolation-status", "validate-isolation-exec-logs",
        "validate-isolation-soft-reboot", "validate-isolation-preflight", "validate-host-reboot",
        "validate-workload", "validate-no-reprovision-handoff",
        "change-to-nspawn", "validate-isolation-status", "validate-isolation-exec-logs",
        "validate-isolation-soft-reboot", "validate-host-reboot", "validate-workload",
        "validate-no-reprovision-handoff", "reset-agent",
    ],
    # The drift condition and the change status: an empty spec declares nothing
    # (NoModeDeclared), a declared mode that is not applied shows
    # AppliedModeDiffers while nothing moves, withdrawing it clears it, and a
    # change refused for want of the reprovision opt-in shows ChangeRefused and
    # is not retried. A change that succeeds ends at AppliedModeMatches;
    # isolation-matrix asserts that after every change, so this suite makes
    # none.
    "isolation-drift": [
        "run-agent", "wait-for-node", "validate-isolation-status", "declare-isolation-mismatch",
        "reconcile-machine-isolation-spec", "validate-reprovision-refused", "validate-isolation-status",
        "reset-agent",
    ],
    # A change that cannot go ahead leaves the node in its mode: declaring the
    # applied mode moves nothing and records nothing, a change that needs a
    # reprovision is refused without the allow-reprovision opt-in, and with
    # ISOLATION_MODE unset (no experimental opt-in) a change to container is
    # refused as ExperimentalNotEnabled. Each time the repave still brings the
    # node back in its applied mode, with no handoff staged and no retry. Run
    # with ISOLATION_MODE unset, nspawn, none or container. The in-place
    # rollback checks are isolation-rollback-in-place.
    "isolation-rollback": [
        "run-agent", "wait-for-node", "validate-isolation-mode", "validate-workload",
        "validate-same-mode-declaration", "validate-reprovision-refused", "validate-experimental-refused",
        "validate-isolation-status", "reset-agent",
    ],
    # A failed in-place change restores the source and the shared host
    # configuration and is not retried, in both directions: container ->
    # nspawn after a change to nspawn on a host without the nspawn runtime is
    # refused before the node is touched, then nspawn -> container. Run with
    # ISOLATION_MODE=container: only a container host keeps its configuration
    # at the shared host paths the digest compares.
    "isolation-rollback-in-place": [
        "run-agent", "wait-for-node", "validate-isolation-mode", "validate-workload",
        "validate-same-mode-declaration", "validate-change-needs-nspawn-runtime",
        "install-nspawn-runtime", "validate-change-rollback-config",
        "change-to-nspawn", "validate-change-rollback-to-container",
        "validate-isolation-status", "reset-agent",
    ],
}


# Suites that change the node to container whatever ISOLATION_MODE is; their
# bootstrap opts in to the experimental mode (suite_needs_container_opt_in).
CONTAINER_OPT_IN_SUITES = frozenset(
    suite for suite, steps in SUITES.items()
    if any(step in ("change-to-container", "validate-change-rollback-to-container") for step in steps)
)


def validate_suites() -> None:
    for suite, steps in SUITES.items():
        unknown = [step for step in steps if step not in COMMANDS]
        if unknown:
            die(f"suite {suite} contains unknown steps: {unknown}")


def suite_needs_container_opt_in(suite: str) -> bool:
    """Report whether a suite changes the node to container, which the agent
    refuses unless the bootstrap opted the host in to the experimental mode."""
    return suite in CONTAINER_OPT_IN_SUITES


def run_suite(node_config: NodeConfig, suite: str) -> None:
    global EXPERIMENTAL_CONTAINER_ISOLATION  # noqa: PLW0603
    validate_suites()
    if suite_needs_container_opt_in(suite) and not EXPERIMENTAL_CONTAINER_ISOLATION:
        log(f"suite {suite!r} changes the node to container; bootstrapping with --experimental-container-isolation")
        EXPERIMENTAL_CONTAINER_ISOLATION = True
    steps = SUITES[suite]
    for index, step in enumerate(steps, start=1):
        log(f"[{index}/{len(steps)}] {suite}: {step}")
        COMMANDS[step](node_config)
    log(f"suite {suite!r} PASSED ({len(steps)} steps)")


def retire_lifecycle_vm() -> None:
    _stop_qemu()
    kubectl(["delete", "node", AGENT_MACHINE_NAME, "--ignore-not-found", "--wait=false"])
    delete_machine_cr()


Command = Callable[[NodeConfig], None]


def _without_node_config(func: Callable[[], None]) -> Command:
    """Adapt a command that does not use node config settings."""
    def command(_node_config: NodeConfig) -> None:
        func()

    return command


COMMANDS: dict[str, Command] = {
    "run-ssh-registration": run_ssh_registration,
    "run-agent-recovery": run_agent_recovery,
    "validate-bootstrap-repair": _without_node_config(validate_bootstrap_repair),
    "configure-kind-kube-proxy": _without_node_config(configure_kind_kube_proxy),
    "validate-host-reboot": _without_node_config(validate_host_reboot),
    "reinstall-agent": reinstall_agent,
    "retire-lifecycle-vm": _without_node_config(retire_lifecycle_vm),
    "collect-logs": _without_node_config(collect_logs),
    "create-vm-bridge": _without_node_config(create_vm_bridge),
    "resolve-host-image": _without_node_config(resolve_host_image),
    "create-vm": _without_node_config(create_vm),
    "prepare-blocked-network-vm": _without_node_config(prepare_blocked_network_vm),
    "block-external-network": _without_node_config(block_external_network),
    "unblock-external-network": _without_node_config(unblock_external_network),
    "ensure-kind-bridge": _without_node_config(ensure_kind_bridge),
    "configure-kind-node-ip": _without_node_config(configure_kind_node_ip),
    "dump-persisted-agent-config": _without_node_config(dump_persisted_agent_config),
    "launch-vm": _without_node_config(launch_vm),
    "run-agent": run_agent,
    "wait-for-node": _without_node_config(wait_for_node),
    "wait-for-node-registered": _without_node_config(wait_for_node_registered),
    "validate-host-nspawn-distro": _without_node_config(validate_host_nspawn_distro),
    "validate-node-config": validate_node_config,
    "validate-device-refresh-after-host-reboot": _without_node_config(
        validate_device_refresh_after_host_reboot,
    ),
    "validate-kube-proxy": _without_node_config(validate_kube_proxy),
    "validate-workload": _without_node_config(validate_workload),
    "install-machine-crd": _without_node_config(install_machine_crd),
    "deploy-unbounded-net-controller": _without_node_config(deploy_unbounded_net_controller),
    "start-machina-controller": _without_node_config(start_machina_controller),
    "validate-machina-controller": _without_node_config(validate_machina_controller),
    "validate-controllers-healthy": _without_node_config(validate_controllers_healthy),
    "delete-machine-cr": _without_node_config(delete_machine_cr),
    "validate-machine-cr-created": validate_machine_cr_created,
    "validate-node-reboot-operation": _without_node_config(validate_node_reboot_operation),
    "validate-host-agent-upgrade": _without_node_config(validate_host_agent_upgrade),
    "validate-agent-upgrade-operation": _without_node_config(validate_agent_upgrade_operation),
    # An agent released before the in-place restart performs this upgrade.
    "validate-agent-upgrade-from-legacy": _without_node_config(lambda: validate_agent_upgrade_operation(in_place=False)),
    "validate-agent-upgrade-rollback": _without_node_config(validate_agent_upgrade_rollback),
    "validate-node-repave-upgrade": validate_node_repave_upgrade,
    "validate-none-repave-pod-cidr": validate_none_repave_pod_cidr,
    "validate-none-repave-daemon-kill": validate_none_repave_survives_daemon_kill,
    "validate-node-configs": _without_node_config(validate_node_config_scenarios),
    "reset-agent": _without_node_config(reset_agent),
    "validate-host-root": _without_node_config(validate_host_root),
    "validate-host-root-linked": _without_node_config(validate_host_root_linked),
    "validate-host-root-moved": _without_node_config(validate_host_root_moved),
    "stage-host-files": _without_node_config(stage_host_files),
    "validate-host-staged-files": _without_node_config(validate_host_staged_files),
    "run-legacy-agent": run_legacy_agent,
    "validate-agent-downgrade-to-legacy": _without_node_config(validate_agent_downgrade_to_legacy),
    "validate-isolation-mode": _without_node_config(validate_isolation_mode),
    "validate-isolation-exec-logs": _without_node_config(validate_isolation_exec_logs),
    "validate-isolation-soft-reboot": _without_node_config(validate_isolation_soft_reboot),
    **{f"change-to-{mode}": (lambda nc, mode=mode: change_isolation_mode(nc, mode)) for mode in ISOLATION_MODES},
    "validate-same-mode-declaration": _without_node_config(validate_same_mode_declaration),
    "validate-reprovision-refused": _without_node_config(validate_reprovision_refused),
    "validate-experimental-refused": _without_node_config(validate_experimental_refused),
    "validate-change-rollback-to-container": lambda nc: validate_change_rollback(nc, "container"),
    "validate-change-rollback-config": validate_change_rollback_config,
    "validate-change-needs-nspawn-runtime": _without_node_config(validate_change_needs_nspawn_runtime),
    "install-nspawn-runtime": _without_node_config(install_nspawn_runtime),
    "validate-no-reprovision-handoff": _without_node_config(validate_no_reprovision_handoff),
    "reset-agent-on-host": _without_node_config(reset_agent_on_host),
    "validate-isolation-status": _without_node_config(validate_isolation_status),
    "reconcile-machine-isolation-spec": _without_node_config(reconcile_machine_isolation_spec),
    "declare-isolation-mismatch": _without_node_config(declare_isolation_mismatch),
    "validate-isolation-preflight": _without_node_config(validate_isolation_preflight),
    "collect-isolation-evidence": _without_node_config(collect_isolation_evidence),
    "cleanup": _without_node_config(cleanup),
}


# Commands that can run before the Kind cluster exists or after it is gone. They
# still get KUBECONFIG pointed at the cluster's own file, so nothing they start
# can reach another cluster; they just do not fail when kind has no cluster.
CLUSTER_OPTIONAL_COMMANDS = frozenset({
    "list-suite", "resolve-host-image", "create-vm", "create-vm-bridge", "cleanup",
    "collect-logs", "collect-isolation-evidence",
})


def pin_kubeconfig(command: str) -> None:
    """Pin every kubeconfig reader to the Kind cluster, or stop.

    The harness never uses the user's default kubeconfig: its current-context
    can change under a running suite and send the suite's secrets and Machines
    to whatever cluster it then names.
    """
    required = command not in CLUSTER_OPTIONAL_COMMANDS
    try:
        path = kind_kubeconfig.pin(REPO_ROOT, KIND_CLUSTER_NAME, required=required)
    except kind_kubeconfig.KubeconfigError as exc:
        die(f"refusing to run {command}: {exc}")
    if path is not None and VERBOSE:
        # stderr: list-suite's stdout is parsed.
        print(f"[INFO]  Using kubeconfig {path} (context {kind_kubeconfig.kind_context(KIND_CLUSTER_NAME)})",
              file=sys.stderr, flush=True)


def main() -> None:
    global VERBOSE  # noqa: PLW0603

    parser = argparse.ArgumentParser(
        description="Agent E2E Kind test harness",
    )
    parser.add_argument(
        "command",
        choices=sorted([*COMMANDS, "run-suite", "list-suite"]),
        help="Subcommand to run",
    )
    parser.add_argument(
        "--verbose",
        action="store_true",
        default=False,
        help="Enable verbose diagnostic output",
    )
    parser.add_argument(
        "--node-config",
        default="",
        help="Path to a JSON node config variant file",
    )
    parser.add_argument(
        "--offline-artifacts-oci-ref",
        default="",
        help="Override offlineArtifactsOCIRef from the node config JSON",
    )
    parser.add_argument(
        "--offline-rootfs-oci-image",
        default="",
        help="Override offlineRootfsOCIImage from the node config JSON",
    )
    parser.add_argument("--suite", choices=sorted(SUITES), default=None)
    args = parser.parse_args()
    VERBOSE = args.verbose
    pin_kubeconfig(args.command)
    node_config = load_node_config(
        args.node_config,
        offline_artifacts_oci_ref_override=args.offline_artifacts_oci_ref,
        offline_rootfs_oci_image_override=args.offline_rootfs_oci_image,
    )

    if args.command in ("run-suite", "list-suite"):
        if not args.suite:
            parser.error("--suite is required")
        validate_suites()
        if args.command == "list-suite":
            print("\n".join(SUITES[args.suite]))
        else:
            run_suite(node_config, args.suite)
    else:
        COMMANDS[args.command](node_config)


if __name__ == "__main__":
    main()
