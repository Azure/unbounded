#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

from __future__ import annotations

import atexit
import base64
import importlib.util
import json
import os
import signal
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import threading
import time
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
TMPDIR = Path(tempfile.mkdtemp())
os.chmod(TMPDIR, 0o755)
SITE = "smoke"
NODE_NAME = "smoke-node"
NODE_NS = "default"
API_GROUP = "unbounded-cloud.io"
API_VERSION = f"{API_GROUP}/v1alpha3"
NODE_LABEL_KEY = "unbounded-cloud.io/smoke-test"
NODE_LABEL_VALUE = "metalman"
METALMAN_NAMESPACE = "unbounded-system"
METALMAN_CONTROLLER_SA = "metalman-controller"
MACHINA_CONTROLLER_SA = "machina-controller"
VM_NAME = "unbounded-metal-smoke"
NET_NAME = "unbounded-metal-smoke"
SUBNET = "192.168.200"
SERVER_IP = f"{SUBNET}.1"
NODE_IP = f"{SUBNET}.10"
KIND_SMOKE_IP = f"{SUBNET}.2"  # IP assigned to the kind container on virbr-smoke
GATEWAY = SERVER_IP
DNS_SERVER = "8.8.8.8"
MAC_ADDRESS = "52:54:00:aa:bb:01"
REDFISH_PORT = 8443
HTTP_PORT = 8880
AGENT_DOWNLOAD_PORT = 8881
CACHE_DIR = TMPDIR / "cache"
ARTIFACT_DIR = TMPDIR / "artifacts"
SERVE_URL = f"http://{SERVER_IP}:{HTTP_PORT}"
AGENT_TARBALL = ARTIFACT_DIR / "unbounded-agent-linux-amd64.tar.gz"
AGENT_DOWNLOAD_URL = f"http://{SERVER_IP}:{AGENT_DOWNLOAD_PORT}/{AGENT_TARBALL.name}"
REGISTRY_PORT = 5555
REGISTRY_CONTAINER = "unbounded-smoke-registry"
IMAGE_NAME = f"localhost:{REGISTRY_PORT}/unbounded/host-ubuntu2404:smoke"
NETBOOT_IMAGE_NAME = f"localhost:{REGISTRY_PORT}/unbounded/netboot:smoke"
AGENT_IMAGE_NAME = f"localhost:{REGISTRY_PORT}/unbounded/agent-ubuntu2404:smoke"
# The agent runs inside a VM on an isolated libvirt network. "localhost" inside
# the VM resolves to the VM's own loopback, not the host.  Use the host's
# bridge IP so the VM can reach the registry over the virtual network.
AGENT_IMAGE_NAME_VM = f"{SERVER_IP}:{REGISTRY_PORT}/unbounded/agent-ubuntu2404:smoke"
BINARY = REPO_ROOT / "bin" / "metalman"
MACHINA_BINARY = REPO_ROOT / "bin" / "machina"
AGENT_BINARY = REPO_ROOT / "bin" / "unbounded-agent"
KUBECTL_UNBOUNDED = REPO_ROOT / "bin" / "kubectl-unbounded"
SERIAL_SOCK = TMPDIR / "console.sock"
QGA_SOCK = TMPDIR / "qga.sock"
# The nspawn machine name used by the agent (must match the constant in
# cmd/agent/internal/goalstates/constants.go - NSpawnMachineKube1).
NSPAWN_MACHINE = "kube1"
# Isolation mode under test, from SMOKE_ISOLATION: nspawn, none or container.
# Empty keeps today's behavior: no spec.isolation is set and the host runs the
# default nspawn mode. none and container are not exercised by default. A new
# mode is added to SMOKE_ISOLATION_MODES and to isolation_debug_commands.
# container is experimental: metalman serve-pxe runs with
# --experimental-container-isolation for it (metalman_isolation_args), so the
# agent configuration it renders opts in.
SMOKE_ISOLATION_MODES = ("nspawn", "none", "container")
SMOKE_ISOLATION = os.environ.get("SMOKE_ISOLATION", "")
if SMOKE_ISOLATION and SMOKE_ISOLATION not in SMOKE_ISOLATION_MODES:
    sys.exit(f"SMOKE_ISOLATION must be one of {', '.join(SMOKE_ISOLATION_MODES)}, got {SMOKE_ISOLATION!r}")
# Agent-owned units of the none mode (pkg/agent/isolation/none/units.go).
NONE_UNITS = ("unbounded-containerd.service", "unbounded-kubelet.service")

KUBECTL = "kubectl"
# The kind cluster the smoke runs against; its container is kind-control-plane.
KIND_CLUSTER = "kind"
VIRSH = ["virsh", "--connect", "qemu:///system"]
DEVNULL = subprocess.DEVNULL

_procs: list[subprocess.Popen[Any]] = []


def log(msg: str) -> None:
    print(f"==> {msg}", file=sys.stderr)


def _load_kind_kubeconfig() -> Any:
    path = REPO_ROOT / "hack" / "agent" / "e2e-kind" / "kind_kubeconfig.py"
    spec = importlib.util.spec_from_file_location("kind_kubeconfig", path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


kind_kubeconfig = _load_kind_kubeconfig()


def pin_kind_kubeconfig(directory: Path = TMPDIR) -> Path:
    """Point every kubeconfig reader at the kind cluster's own kubeconfig.

    The smoke creates Machines, secrets and RBAC. Run against the default
    kubeconfig, they would go to whatever its current-context names, which
    another shell can change mid-run. Stops before anything else when the
    kubeconfig is not the kind cluster's alone.
    """
    try:
        path = kind_kubeconfig.pin(REPO_ROOT, KIND_CLUSTER, path=directory / "kind.kubeconfig")
    except kind_kubeconfig.KubeconfigError as exc:
        # Not die(): its debug collection would run kubectl.
        sys.exit(f"FAIL: refusing to run the smoke: {exc}")
    log(f"Using kubeconfig {path} (context {kind_kubeconfig.kind_context(KIND_CLUSTER)})")
    return path


def die(msg: str) -> None:
    print(f"FAIL: {msg}", file=sys.stderr)
    try:
        collect_debug_logs()
    except Exception as e:
        log(f"  (debug log collection failed: {e})")
    sys.exit(1)


def run(args: list[str], **kw: Any) -> subprocess.CompletedProcess[str]:
    return subprocess.run(args, check=True, **kw)


def run_quiet(args: list[str], **kw: Any) -> subprocess.CompletedProcess[str]:
    return subprocess.run(args, stdout=DEVNULL, stderr=DEVNULL, **kw)


def _forward_lines(stream: Any, log_file: Any) -> None:
    """Read lines from *stream*, write to both *log_file* and stderr."""
    for line in stream:
        log_file.write(line)
        log_file.flush()
        sys.stderr.write(line)
        sys.stderr.flush()


def spawn(args: list[str], log_path: Path | str) -> subprocess.Popen[Any]:
    """Start a background process, teeing its output to *log_path* and stderr."""
    log_file = open(log_path, "w")  # noqa: SIM115 - intentionally long-lived
    proc = subprocess.Popen(
        args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        start_new_session=True,
    )
    threading.Thread(
        target=_forward_lines,
        args=(proc.stdout, log_file),
        daemon=True,
    ).start()
    _procs.append(proc)
    return proc


def check_procs() -> None:
    """Die if any spawned background process has exited non-zero."""
    for proc in _procs:
        ret = proc.poll()
        if ret is not None and ret != 0:
            die(f"Background process {proc.args} exited with code {ret}")


def forward_console(sock_path: Path) -> None:
    """Connect to the VM serial console and copy output to stderr.

    Runs in a daemon thread.  Re-connects whenever the socket disappears
    (the VM may be powered off and back on during the test).
    """
    while True:
        # Wait for the socket to appear.
        conn = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            conn.connect(str(sock_path))
        except (FileNotFoundError, ConnectionRefusedError, OSError):
            conn.close()
            time.sleep(1)
            continue

        try:
            while True:
                data = conn.recv(4096)
                if not data:
                    break
                sys.stderr.buffer.write(data)
                sys.stderr.buffer.flush()
        except OSError:
            pass
        finally:
            conn.close()

        # Socket closed - VM probably rebooted.  Retry.
        time.sleep(1)


def guest_exec(command: str, timeout: int = 30) -> tuple[int, str, str]:
    """Execute a command inside the VM via the QEMU guest agent.

    Returns (exit_code, stdout, stderr).  Requires the guest agent channel
    to be configured on the VM and the qemu-guest-agent service running
    inside the guest.
    """
    exec_req = json.dumps({
        "execute": "guest-exec",
        "arguments": {
            "path": "/bin/bash",
            "arg": ["-c", command],
            "capture-output": True,
        },
    })
    result = subprocess.run(
        [*VIRSH, "qemu-agent-command", VM_NAME, exec_req],
        capture_output=True, text=True, timeout=10,
    )
    if result.returncode != 0:
        raise RuntimeError(f"guest-exec failed: {result.stderr.strip()}")
    pid = json.loads(result.stdout)["return"]["pid"]

    # Poll guest-exec-status until the process exits.
    deadline = time.monotonic() + timeout
    while True:
        status_req = json.dumps({
            "execute": "guest-exec-status",
            "arguments": {"pid": pid},
        })
        result = subprocess.run(
            [*VIRSH, "qemu-agent-command", VM_NAME, status_req],
            capture_output=True, text=True, timeout=10,
        )
        if result.returncode != 0:
            raise RuntimeError(f"guest-exec-status failed: {result.stderr.strip()}")
        status = json.loads(result.stdout)["return"]
        if status.get("exited"):
            exit_code = status.get("exitcode", -1)
            stdout = base64.b64decode(status.get("out-data", "")).decode("utf-8", errors="replace")
            stderr = base64.b64decode(status.get("err-data", "")).decode("utf-8", errors="replace")
            return exit_code, stdout, stderr
        if time.monotonic() > deadline:
            raise TimeoutError(f"guest-exec pid {pid} did not exit within {timeout}s")
        time.sleep(0.5)


def metalman_isolation_args() -> list[str]:
    """Return the serve-pxe flags the isolation mode under test needs.

    container is experimental: without the flag metalman neither starts the
    HostReplace nor renders an agent configuration for the Machine, and the
    agent would refuse the mode without the opt-in the flag writes."""
    if SMOKE_ISOLATION == "container":
        return ["--experimental-container-isolation"]
    return []


def isolation_debug_commands() -> list[tuple[str, str]]:
    """Return the node-stack diagnostics for the isolation mode under test."""
    if SMOKE_ISOLATION == "none":
        # The node stack is agent-owned host units; there is no machine.
        return [
            ("node stack unit status (none)", f"systemctl --no-pager status {' '.join(NONE_UNITS)}"),
            ("node stack journal (none)", (
                "journalctl --no-pager -n 200 " + " ".join(f"-u {u}" for u in NONE_UNITS)
            )),
        ]
    if SMOKE_ISOLATION == "container":
        # The supervising units are unbounded-node-<slot>.service
        # (container.UnitName); exec and logs go through the node stack itself.
        return [
            ("node stack unit status (container)", "systemctl --no-pager status 'unbounded-node-*.service'"),
            ("node stack logs (container)", "unbounded-agent logs --lines 200"),
            ("node stack units (container)", "unbounded-agent exec -- systemctl --no-pager list-units"),
        ]
    return [
        ("machinectl list", "machinectl list --no-pager"),
        ("nspawn machine status", f"machinectl status {NSPAWN_MACHINE} --no-pager"),
        ("kubelet journal (nspawn)", (
            f"systemd-run --pipe --wait --machine={NSPAWN_MACHINE} "
            "journalctl --no-pager -n 200 -u kubelet.service"
        )),
        ("containerd journal (nspawn)", (
            f"systemd-run --pipe --wait --machine={NSPAWN_MACHINE} "
            "journalctl --no-pager -n 100 -u containerd.service"
        )),
        ("kubelet service status (nspawn)", (
            f"systemd-run --pipe --wait --machine={NSPAWN_MACHINE} "
            "systemctl --no-pager status kubelet.service"
        )),
    ]


def collect_debug_logs() -> None:
    """Use the QEMU guest agent to dump kubelet and agent debug information.

    Best-effort: failures are logged but do not abort the test.
    """
    log("Collecting debug logs from VM via QEMU guest agent...")
    commands = [
        # Network diagnostics - must come first to diagnose download hangs.
        ("resolv.conf", "cat /etc/resolv.conf"),
        ("ip addr", "ip -4 addr show"),
        ("ip route", "ip route show"),
        ("dns test (dl.k8s.io)", "timeout 5 getent hosts dl.k8s.io || echo 'DNS FAILED'"),
        ("curl test (dl.k8s.io)", "timeout 10 curl -sS -o /dev/null -w '%{http_code}' https://dl.k8s.io/ || echo 'CURL FAILED'"),
        ("dns test (github.com)", "timeout 5 getent hosts github.com || echo 'DNS FAILED'"),
        ("iptables nat", "iptables -t nat -L -n 2>/dev/null || nft list ruleset 2>/dev/null | head -60"),
        # Agent and service logs.
        ("systemctl status", "systemctl --no-pager status"),
        ("unbounded-agent journal", "journalctl --no-pager -n 200 -u cloud-final.service"),
        *isolation_debug_commands(),
    ]
    for label, cmd in commands:
        log(f"  --- {label} ---")
        try:
            exit_code, stdout, stderr = guest_exec(cmd, timeout=30)
            if stdout:
                sys.stderr.write(stdout)
                sys.stderr.flush()
            if stderr:
                sys.stderr.write(stderr)
                sys.stderr.flush()
        except (RuntimeError, TimeoutError, subprocess.TimeoutExpired, OSError) as e:
            log(f"  (failed to collect {label}: {e})")

    # Kubernetes-side diagnostics (run from the host via kubectl).
    # These commands survive the QEMU guest agent dying inside the VM, which
    # is critical because the in-guest collectors above frequently fail with
    # "Guest agent is not responding" by the time the test gives up.
    k8s_commands = [
        ("kubectl describe node", [KUBECTL, "describe", "node", NODE_NAME]),
        ("kubectl get pods -A", [KUBECTL, "get", "pods", "-A", "-o", "wide"]),
        ("kubectl get events", [
            KUBECTL, "get", "events", "-A", "--sort-by=.lastTimestamp",
        ]),
    ]
    # Logs from system pods scheduled on the smoke-node kubelet. kindnet and
    # kube-proxy crashing in CrashLoopBackOff is the most common failure mode
    # seen in CI; capturing both the current and previous container logs is
    # what makes the failure diagnosable after the fact.
    node_pod_labels = [
        ("kindnet", "app=kindnet"),
        ("kube-proxy", "k8s-app=kube-proxy"),
    ]
    for name, selector in node_pod_labels:
        k8s_commands.append((
            f"kubectl get {name} pods on smoke-node",
            [KUBECTL, "-n", "kube-system", "get", "pods",
             "-l", selector,
             "--field-selector", f"spec.nodeName={NODE_NAME}",
             "-o", "wide"],
        ))
    for label, cmd in k8s_commands:
        log(f"  --- {label} ---")
        try:
            result = subprocess.run(
                cmd, capture_output=True, text=True, timeout=15,
            )
            if result.stdout:
                sys.stderr.write(result.stdout)
                sys.stderr.flush()
            if result.stderr:
                sys.stderr.write(result.stderr)
                sys.stderr.flush()
        except Exception as e:
            log(f"  (failed to collect {label}: {e})")

    # For each system pod scheduled on smoke-node, also dump per-pod
    # describe, current container logs, and previous (crashed) container
    # logs. The previous logs are usually the only place that records why
    # kindnet exited.
    for name, selector in node_pod_labels:
        try:
            result = subprocess.run(
                [KUBECTL, "-n", "kube-system", "get", "pods",
                 "-l", selector,
                 "--field-selector", f"spec.nodeName={NODE_NAME}",
                 "-o", "jsonpath={.items[*].metadata.name}"],
                capture_output=True, text=True, timeout=15,
            )
            pod_names = result.stdout.split() if result.returncode == 0 else []
        except Exception as e:
            log(f"  (failed to list {name} pods: {e})")
            continue
        for pod in pod_names:
            for label, cmd in (
                (f"kubectl describe pod {pod}",
                 [KUBECTL, "-n", "kube-system", "describe", "pod", pod]),
                (f"kubectl logs {pod}",
                 [KUBECTL, "-n", "kube-system", "logs", pod,
                  "--all-containers=true", "--tail=200"]),
                (f"kubectl logs --previous {pod}",
                 [KUBECTL, "-n", "kube-system", "logs", pod,
                  "--all-containers=true", "--previous", "--tail=200"]),
            ):
                log(f"  --- {label} ---")
                try:
                    result = subprocess.run(
                        cmd, capture_output=True, text=True, timeout=15,
                    )
                    if result.stdout:
                        sys.stderr.write(result.stdout)
                        sys.stderr.flush()
                    if result.stderr:
                        sys.stderr.write(result.stderr)
                        sys.stderr.flush()
                except Exception as e:
                    log(f"  (failed to collect {label}: {e})")

    log("  --- end debug logs ---")


def clean_libvirt() -> None:
    for cmd in [
        [*VIRSH, "destroy", VM_NAME],
        [*VIRSH, "undefine", VM_NAME, "--nvram"],
        [*VIRSH, "net-destroy", NET_NAME],
        [*VIRSH, "net-undefine", NET_NAME],
    ]:
        run_quiet(cmd)
    # Remove stale bridge left behind by a previous net-destroy.
    run_quiet(["sudo", "ip", "link", "delete", "virbr-smoke"])
    # Remove veth pair used to connect kind container to virbr-smoke.
    run_quiet(["sudo", "ip", "link", "delete", "veth-kind-smoke"])
    # Kill any leftover Redfish fixture from a previous run.
    run_quiet(["sudo", "pkill", "-f", "metalman-redfish-fixture.py"])
    # Kill any leftover metalman serve-pxe from a previous run.
    # Use the binary path to avoid matching this script (smoke-metalman.py).
    run_quiet(["sudo", "pkill", "-f", "bin/metalman"])
    # Kill any leftover artifact download server from a previous run.
    run_quiet(["sudo", "pkill", "-f", f"python3 -m http.server {AGENT_DOWNLOAD_PORT}"])
    # Stop and remove leftover local registry container.
    run_quiet(["docker", "rm", "-f", REGISTRY_CONTAINER])
    # Delete stale leader-election leases so new processes acquire immediately.
    run_quiet([KUBECTL, "-n", METALMAN_NAMESPACE, "delete", "lease",
               f"metalman-{SITE}"])
    time.sleep(1)


_cleaning_up = False


def cleanup() -> None:
    global _cleaning_up
    if _cleaning_up:
        return
    _cleaning_up = True
    log("Cleaning up...")
    for proc in _procs:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except OSError:
            pass
    for proc in _procs:
        try:
            proc.wait(timeout=5)
        except (OSError, subprocess.TimeoutExpired):
            try:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait(timeout=5)
            except (OSError, subprocess.TimeoutExpired):
                pass
    clean_libvirt()
    # Remove iptables rules that were added for VM ↔ kind connectivity.
    # Use check=False so these are best-effort (rules may not exist if setup
    # failed before they were inserted).
    run_quiet(["sudo", "iptables", "-D", "FORWARD", "-i", "virbr-smoke", "-j", "ACCEPT"], check=False)
    run_quiet(["sudo", "iptables", "-D", "FORWARD", "-o", "virbr-smoke", "-j", "ACCEPT"], check=False)
    run_quiet(["sudo", "iptables", "-t", "raw", "-D", "PREROUTING",
               "-i", "virbr-smoke", "-j", "ACCEPT"], check=False)
    shutil.rmtree(TMPDIR, ignore_errors=True)


def _sigint_handler(sig: int, frame: Any) -> None:
    cleanup()
    sys.exit(1)


def kubectl(args: list[str], **kw: Any) -> subprocess.CompletedProcess[str]:
    return run([KUBECTL, *args], **kw)


def write_service_account_kubeconfig(namespace: str, service_account: str, path: Path) -> None:
    token = run(
        [KUBECTL, "-n", namespace, "create", "token", service_account, "--duration=2h"],
        capture_output=True,
        text=True,
    ).stdout.strip()
    if not token:
        die(f"Failed to create token for ServiceAccount {namespace}/{service_account}")

    raw_config = run(
        [KUBECTL, "config", "view", "--raw", "--minify", "-o", "json"],
        capture_output=True,
        text=True,
    ).stdout
    current = json.loads(raw_config)
    clusters = current.get("clusters", [])
    if len(clusters) != 1:
        die(f"Expected one current kubeconfig cluster, got {len(clusters)}")
    cluster_name = clusters[0]["name"]

    user_name = f"{namespace}:{service_account}"
    kubeconfig = {
        "apiVersion": "v1",
        "kind": "Config",
        "clusters": clusters,
        "contexts": [{
            "name": user_name,
            "context": {
                "cluster": cluster_name,
                "namespace": namespace,
                "user": user_name,
            },
        }],
        "current-context": user_name,
        "users": [{"name": user_name, "user": {"token": token}}],
    }

    path.write_text(json.dumps(kubeconfig), encoding="utf-8")
    os.chmod(path, 0o600)


def apiserver_url() -> str:
    result = run(
        [
            KUBECTL, "config", "view", "--minify",
            "-o", "jsonpath={.clusters[0].cluster.server}",
        ],
        capture_output=True,
        text=True,
    )
    url = result.stdout.strip()

    # When running against a kind cluster the kubeconfig points at
    # 127.0.0.1:<nodeport> which is unreachable from the VM.  Rewrite to
    # KIND_SMOKE_IP which is the kind container's address on virbr-smoke,
    # the same L2 network the VM is on.  The Docker bridge IP
    # (172.18.0.x) is NOT routable from the VM because iptables isolation
    # rules block forwarding between bridges.
    from urllib.parse import urlparse
    parsed = urlparse(url)
    if parsed.hostname in ("127.0.0.1", "localhost", "::1"):
        url = f"{parsed.scheme}://{KIND_SMOKE_IP}:6443"
        log(f"  Rewrote apiserver URL to {url} (kind container on virbr-smoke)")

    return url


def configure_kind_control_plane_node_ip(container: str, node_ip: str) -> None:
    """Make the kind control-plane Node advertise its VM-reachable IP."""
    log(f"Configuring {container} kubelet node IP as {node_ip}")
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
        printf 'KUBELET_KUBEADM_ARGS="%s --node-ip={node_ip}"\n' "$new_args" >/var/lib/kubelet/kubeadm-flags.env
        systemctl restart kubelet
    """)
    run(["docker", "exec", container, "sh", "-c", script])

    for elapsed in range(120):
        result = subprocess.run(
            [KUBECTL, "get", "node", container, "-o", "json"],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            node = json.loads(result.stdout)
            internal_ips = [
                address.get("address", "")
                for address in node.get("status", {}).get("addresses", [])
                if address.get("type") == "InternalIP"
            ]
            if internal_ips == [node_ip]:
                log(f"  Node '{container}' advertises InternalIP {node_ip}")
                return
            if elapsed > 0 and elapsed % 15 == 0:
                log(f"    ({elapsed}s) InternalIP addresses: {internal_ips}")
        time.sleep(1)

    die(f"Timed out waiting for Node '{container}' to advertise only InternalIP {node_ip}")


def configure_kind_kube_proxy_apiserver(api_server: str) -> None:
    """Make newly scheduled kind kube-proxy pods use the VM-reachable API URL."""
    log(f"Configuring kind kube-proxy API server as {api_server}")
    result = run(
        [KUBECTL, "-n", "kube-system", "get", "configmap", "kube-proxy", "-o", "json"],
        capture_output=True,
        text=True,
    )
    config_map = json.loads(result.stdout)
    kubeconfig = config_map["data"]["kubeconfig.conf"]
    lines = kubeconfig.splitlines()
    server_lines = [index for index, line in enumerate(lines) if line.lstrip().startswith("server:")]
    if len(server_lines) != 1:
        die(f"Expected one kube-proxy API server entry, got {len(server_lines)}")
    index = server_lines[0]
    indentation = lines[index][:-len(lines[index].lstrip())]
    lines[index] = f"{indentation}server: {api_server}"
    config_map["data"]["kubeconfig.conf"] = "\n".join(lines) + "\n"
    run(
        [KUBECTL, "replace", "-f", "-"],
        input=json.dumps(config_map),
        text=True,
    )


def _probe_vm_network() -> None:
    """Run quick network diagnostics inside the VM via guest agent."""
    log("  Probing VM network (one-time diagnostic)...")
    for label, cmd in [
        ("resolv.conf", "cat /etc/resolv.conf"),
        ("ip route", "ip route show"),
        ("dns dl.k8s.io", "timeout 5 getent hosts dl.k8s.io 2>&1 || echo 'DNS FAILED'"),
        ("curl dl.k8s.io", "timeout 10 curl -sSf -o /dev/null -w '%{http_code}' https://dl.k8s.io/ 2>&1 || echo 'CURL FAILED'"),
    ]:
        try:
            _, stdout, stderr = guest_exec(cmd, timeout=15)
            out = (stdout + stderr).strip()
            log(f"    [{label}] {out}")
        except Exception as e:
            log(f"    [{label}] (failed: {e})")


def _vm_is_running() -> bool:
    """Return True if the VM domain is in 'running' state."""
    result = subprocess.run(
        [*VIRSH, "domstate", VM_NAME],
        capture_output=True, text=True,
    )
    return result.returncode == 0 and "running" in result.stdout.strip()


def wait_vm_state(expected: str, timeout: int = 300) -> None:
    """Wait for the libvirt domain state to contain *expected*."""
    log(f"  Waiting for VM '{VM_NAME}' state to contain {expected!r}...")
    last_state = ""
    for elapsed in range(timeout):
        check_procs()
        result = subprocess.run(
            [*VIRSH, "domstate", VM_NAME],
            capture_output=True, text=True,
        )
        state = result.stdout.strip() if result.returncode == 0 else result.stderr.strip()
        if expected in state:
            log(f"  VM '{VM_NAME}' state is {state!r}")
            return
        if elapsed > 0 and elapsed % 15 == 0 and state != last_state:
            last_state = state
            log(f"    ({elapsed}s) VM state={state or 'unknown'}")
        time.sleep(1)
    die(f"Timed out waiting for VM '{VM_NAME}' state to contain {expected!r}")


def wait_guest_agent(timeout: int = 300) -> None:
    """Wait until the guest OS responds through the QEMU guest agent."""
    log("  Waiting for QEMU guest agent to respond...")
    for elapsed in range(timeout):
        check_procs()
        try:
            exit_code, _, _ = guest_exec("true", timeout=10)
            if exit_code == 0:
                log("  QEMU guest agent is responsive")
                return
        except (RuntimeError, TimeoutError, subprocess.TimeoutExpired, OSError):
            pass
        if elapsed > 0 and elapsed % 15 == 0:
            log(f"    ({elapsed}s) guest agent not responsive yet")
        time.sleep(1)
    die("Timed out waiting for QEMU guest agent")


def machine_status() -> str | None:
    """Return a short summary of Machine conditions, or None."""
    result = subprocess.run(
        [KUBECTL, "get", f"machines.{API_GROUP}", NODE_NAME,
         "-o", "jsonpath={.status.conditions[*].type}"],
        capture_output=True, text=True,
    )
    if result.returncode != 0:
        return None
    return result.stdout.strip() or None


def machine_jsonpath(jsonpath: str, machine: str = NODE_NAME) -> str:
    """Return a Machine jsonpath value, or an empty string when it is unset."""
    result = subprocess.run(
        [KUBECTL, "get", f"machines.{API_GROUP}", machine,
         "-o", f"jsonpath={{{jsonpath}}}"],
        capture_output=True, text=True,
    )
    if result.returncode != 0:
        return ""
    return result.stdout.strip()


def wait_for_machine_value(
    jsonpath: str,
    description: str,
    timeout: int = 600,
    machine: str = NODE_NAME,
) -> str:
    """Wait for a non-empty Machine jsonpath value and return it."""
    log(f"  Waiting for {description}...")
    for elapsed in range(timeout):
        check_procs()
        value = machine_jsonpath(jsonpath, machine)
        if value:
            log(f"  Observed {description}")
            return value
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"    ({elapsed}s) {description} not recorded yet")
        time.sleep(1)
    die(f"Timed out waiting for {description}")


def patch_machine_netboot(netboot: dict[str, Any], machine: str = NODE_NAME) -> None:
    """Merge a patch into spec.host.netboot."""
    patch = {"spec": {"host": {"netboot": netboot}}}
    kubectl([
        "patch", f"machines.{API_GROUP}", machine,
        "--type=merge", "-p", json.dumps(patch),
    ])


def trust_observed_redfish_certificate(machine: str = NODE_NAME, timeout: int = 600) -> str:
    """Simulate `kubectl unbounded machine trust` for the Redfish certificate."""
    existing = machine_jsonpath(".spec.host.netboot.redfish.certFingerprint", machine)
    if existing:
        log("  Redfish certificate fingerprint is already trusted")
        return existing
    fingerprint = wait_for_machine_value(
        ".status.redfish.observedCertFingerprint",
        "observed Redfish certificate fingerprint",
        timeout,
        machine,
    )
    patch_machine_netboot({"redfish": {"certFingerprint": fingerprint}}, machine)
    log(f"  Trusted Redfish certificate fingerprint {fingerprint}")
    return fingerprint


def wait_machine_condition(
    condition_type: str,
    status: str = "True",
    timeout: int = 300,
    machine: str = NODE_NAME,
) -> None:
    """Wait for a Machine condition to reach the requested status."""
    log(f"  Waiting for Machine condition {condition_type}={status}...")
    for elapsed in range(timeout):
        check_procs()
        result = subprocess.run(
            [KUBECTL, "get", f"machines.{API_GROUP}", machine, "-o", "json"],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            try:
                conditions = json.loads(result.stdout).get("status", {}).get("conditions", [])
            except json.JSONDecodeError:
                conditions = []
            for condition in conditions:
                if condition.get("type") != condition_type:
                    continue
                if condition.get("status") == status:
                    log(f"  Machine condition {condition_type}={status}")
                    return
                if elapsed > 0 and elapsed % 30 == 0:
                    log(
                        f"    ({elapsed}s) {condition_type} status={condition.get('status', '')}"
                        f" reason={condition.get('reason', '')}"
                    )
                break
        time.sleep(1)
    die(f"Timed out waiting for Machine condition {condition_type}={status}")


def wait_k8s_node(name: str, timeout: int = 1800) -> None:
    log(f"  Waiting for Kubernetes Node '{name}' to appear...")
    last_status: str | None = None
    net_diag_done = False
    for elapsed in range(timeout):
        check_procs()
        result = subprocess.run(
            [KUBECTL, "get", "node", name, "-o", "json"],
            capture_output=True, text=True,
        )
        if result.returncode != 0:
            if elapsed > 0 and elapsed % 30 == 0:
                status = machine_status()
                if status != last_status:
                    last_status = status
                log(f"    ({elapsed}s) Machine conditions: {status or 'none'}")

                # Check if the VM is still alive; bail early if it crashed.
                if not _vm_is_running():
                    # Log host disk free space to help diagnose qcow2 growth.
                    df = subprocess.run(
                        ["df", "-h", str(TMPDIR)],
                        capture_output=True, text=True,
                    )
                    log(f"    Host disk:\n{df.stdout}")
                    die(f"VM '{VM_NAME}' is no longer running (crashed or shut down)")

                # Run network diagnostics once after 180s if still stuck.
                if elapsed >= 180 and not net_diag_done:
                    net_diag_done = True
                    _probe_vm_network()
            time.sleep(1)
            continue
        log(f"  Node '{name}' appeared in cluster")
        return
    die(f"Timed out waiting for Node '{name}'")


def get_node_boot_id(name: str) -> str:
    result = subprocess.run(
        [KUBECTL, "get", "node", name, "-o", "jsonpath={.status.nodeInfo.bootID}"],
        capture_output=True, text=True,
    )
    if result.returncode != 0:
        die(f"Failed to read Node '{name}' boot ID: {result.stderr.strip()}")
    boot_id = result.stdout.strip()
    if not boot_id:
        die(f"Node '{name}' has no status.nodeInfo.bootID")
    return boot_id


def wait_node_boot_id_changed(name: str, previous_boot_id: str, timeout: int = 600) -> None:
    log(f"  Waiting for Node '{name}' boot ID to change...")
    for elapsed in range(timeout):
        check_procs()
        result = subprocess.run(
            [KUBECTL, "get", "node", name, "-o", "jsonpath={.status.nodeInfo.bootID}"],
            capture_output=True, text=True,
        )
        boot_id = result.stdout.strip() if result.returncode == 0 else ""
        if boot_id and boot_id != previous_boot_id:
            log(f"  Node '{name}' boot ID changed")
            return
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"    ({elapsed}s) bootID={boot_id or 'not set'}")
        time.sleep(1)
    die(f"Timed out waiting for Node '{name}' boot ID to change")


def _restart_crashing_pods(node_name: str, namespace: str, label: str) -> None:
    """Delete pods matching *label* on *node_name* that are in CrashLoopBackOff.

    This resets the exponential backoff timer so the pod gets a fresh start.
    Useful when a DaemonSet pod crashes transiently during node initialization
    (e.g. kindnet racing with network setup on a QEMU VM).
    """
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
        for cs in pod.get("status", {}).get("containerStatuses", []):
            if cs.get("ready"):
                continue
            waiting = cs.get("state", {}).get("waiting", {})
            terminated = cs.get("state", {}).get("terminated", {})
            restart_count = cs.get("restartCount", 0)
            waiting_reason = waiting.get("reason")
            terminated_reason = terminated.get("reason")
            if restart_count >= 2 or waiting_reason == "CrashLoopBackOff":
                log(f"    Deleting crashing pod {pod_name} "
                    f"(restarts={restart_count}, waiting={waiting_reason or 'none'}, "
                    f"terminated={terminated_reason or 'none'}) to reset backoff")
                subprocess.run(
                    [KUBECTL, "delete", "pod", "-n", namespace, pod_name,
                     "--grace-period=0", "--force"],
                    capture_output=True, text=True,
                )


def assert_node_ready(name: str, timeout: int = 720) -> None:
    """Assert the Node reaches Ready status within timeout seconds.

    The timeout must be generous enough to survive multiple kindnet
    CrashLoopBackOff cycles. In CI kindnet can need several fresh pod
    attempts before it writes the CNI config; 720s accommodates the slow
    tail without hiding real boot failures.
    """
    log(f"  Waiting for Node '{name}' to become Ready...")
    pod_restart_interval = 30  # seconds between CrashLoopBackOff resets
    last_restart_attempt = 0
    for elapsed in range(timeout):
        check_procs()
        result = subprocess.run(
            [KUBECTL, "get", "node", name, "-o",
             "jsonpath={.status.conditions[?(@.type=='Ready')].status}"],
            capture_output=True, text=True,
        )
        if result.returncode == 0 and result.stdout.strip() == "True":
            log(f"  Node '{name}' is Ready")
            return
        if elapsed > 0 and elapsed % 30 == 0:
            log(f"    ({elapsed}s) Node not yet Ready")
        # Periodically reset failing critical DaemonSet pods. Kindnet can fail
        # transiently during VM network initialization and may sit in Error
        # before Kubernetes reports CrashLoopBackOff.
        if elapsed >= 30 and elapsed - last_restart_attempt >= pod_restart_interval:
            _restart_crashing_pods(name, "kube-system", "app=kindnet")
            last_restart_attempt = elapsed
        time.sleep(1)
    die(f"Timed out waiting for Node '{name}' to become Ready")


def assert_node_label(name: str, key: str, value: str) -> None:
    result = subprocess.run(
        [KUBECTL, "get", "node", name, "-o", "json"],
        capture_output=True, text=True,
    )
    if result.returncode != 0:
        die(f"Failed to read Node '{name}': {result.stderr.strip()}")

    node = json.loads(result.stdout)
    labels = node.get("metadata", {}).get("labels", {})
    got = labels.get(key)
    if got != value:
        die(f"Node '{name}' label {key!r} = {got!r}, want {value!r}")

    log(f"  Node '{name}' has label {key}={value}")


def operation_targets_node(op: dict[str, Any]) -> bool:
    if op.get("spec", {}).get("machineRef") == NODE_NAME:
        return True
    for target in op.get("status", {}).get("targets", []):
        if target.get("machineRef") == NODE_NAME:
            return True
    return False


def find_host_replace_operation(items: list[dict[str, Any]]) -> dict[str, Any] | None:
    candidates = [
        op for op in items
        if op.get("spec", {}).get("operationKind") == "HostReplace" and operation_targets_node(op)
    ]
    if not candidates:
        return None
    return sorted(candidates, key=lambda op: (
        op.get("metadata", {}).get("creationTimestamp", ""),
        op.get("metadata", {}).get("name", ""),
    ))[0]


def assert_cloud_init_done(timeout: int = 900) -> None:
    """Assert the HostReplace operation's CloudInitDone condition is True/Succeeded.

    Called before waiting for the Kubernetes Node to appear because
    cloud-init must finish before the kubelet can join the cluster.
    Fails fast if the condition transitions to Failed so that the
    smoke test does not wait for the full node-join timeout.
    """
    log(f"  Waiting for HostReplace MachineOperation CloudInitDone condition for '{NODE_NAME}'...")
    for elapsed in range(timeout):
        check_procs()
        result = subprocess.run(
            [KUBECTL, "get", f"machineoperations.{API_GROUP}", "-o", "json"],
            capture_output=True, text=True,
        )
        op_name = ""
        phase = ""
        status = ""
        reason = ""
        message = ""
        if result.returncode == 0:
            try:
                op = find_host_replace_operation(json.loads(result.stdout).get("items", []))
                if op is not None:
                    op_name = op.get("metadata", {}).get("name", "")
                    op_status = op.get("status", {})
                    phase = op_status.get("phase", "")
                    message = op_status.get("message", "")
                    for c in op_status.get("conditions", []):
                        if c.get("type") == "CloudInitDone":
                            status = c.get("status", "")
                            reason = c.get("reason", "")
                            message = c.get("message", "")
                            break
            except (json.JSONDecodeError, KeyError):
                pass

        if phase == "Failed":
            die(f"HostReplace MachineOperation '{op_name}' failed: {message}")
        if status == "True":
            if reason != "Succeeded":
                die(f"CloudInitDone condition is True but reason is {reason!r}, expected 'Succeeded'")
            log(f"  MachineOperation '{op_name}' CloudInitDone condition is True/Succeeded")
            return
        if status == "False" and reason == "Failed":
            die(f"Cloud-init failed: {message}")
        if elapsed > 0 and elapsed % 30 == 0:
            if op_name:
                log(f"    ({elapsed}s) MachineOperation '{op_name}' phase={phase or 'empty'} CloudInitDone status={status or 'not set'} reason={reason or 'not set'}")
            else:
                log(f"    ({elapsed}s) HostReplace MachineOperation not found yet")
        time.sleep(1)
    die(f"Timed out waiting for CloudInitDone condition on HostReplace MachineOperation for '{NODE_NAME}'")


def wait_machine_operation_complete(name: str, timeout: int = 1800) -> None:
    log(f"  Waiting for MachineOperation '{name}' to complete...")
    for elapsed in range(timeout):
        check_procs()
        result = subprocess.run(
            [KUBECTL, "get", f"machineoperations.{API_GROUP}", name, "-o", "json"],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            op = json.loads(result.stdout)
            status = op.get("status", {})
            phase = status.get("phase", "")
            message = status.get("message", "")
            targets = status.get("targets", [])
            if phase == "Complete":
                if not targets:
                    die(f"MachineOperation '{name}' completed without status.targets")
                target = targets[0]
                if target.get("machineRef") != NODE_NAME or target.get("phase") != "Complete":
                    die(f"MachineOperation '{name}' has unexpected target status: {target}")
                log(f"  MachineOperation '{name}' completed")
                return
            if phase == "Failed":
                die(f"MachineOperation '{name}' failed: {message}; targets={targets}")
            if elapsed > 0 and elapsed % 30 == 0:
                log(f"    ({elapsed}s) MachineOperation phase={phase or 'empty'} message={message or 'empty'} targets={targets}")
        elif elapsed > 0 and elapsed % 30 == 0:
            log(f"    ({elapsed}s) MachineOperation '{name}' not found yet")
        time.sleep(1)
    die(f"Timed out waiting for MachineOperation '{name}'")


def create_machine_operation(
    name: str,
    kind: str,
    *,
    machine_ref: str = NODE_NAME,
    ttl_seconds: int = 3600,
) -> str:
    spec: dict[str, Any] = {
        "operationKind": kind,
        "machineRef": machine_ref,
        "ttlSecondsAfterFinished": ttl_seconds,
    }

    operation = {
        "apiVersion": API_VERSION,
        "kind": "MachineOperation",
        "metadata": {"name": name},
        "spec": spec,
    }
    kubectl(["apply", "-f", "-"], input=json.dumps(operation).encode(), stdout=DEVNULL)
    return name


def create_selector_operation(name: str, kind: str, site: str, *, ttl_seconds: int = 3600) -> str:
    operation = {
        "apiVersion": API_VERSION,
        "kind": "MachineOperation",
        "metadata": {"name": name},
        "spec": {
            "operationKind": kind,
            "machineSelector": {"matchLabels": {f"{API_GROUP}/site": site}},
            "ttlSecondsAfterFinished": ttl_seconds,
        },
    }
    kubectl(["apply", "-f", "-"], input=json.dumps(operation).encode(), stdout=DEVNULL)
    return name


def wait_selector_operation_complete(name: str, *, machines: int, timeout: int = 1800) -> None:
    """Wait for a selector operation. Its status carries counts, not targets."""
    log(f"  Waiting for selector MachineOperation '{name}' to complete...")
    for elapsed in range(timeout):
        check_procs()
        result = subprocess.run(
            [KUBECTL, "get", f"machineoperations.{API_GROUP}", name, "-o", "json"],
            capture_output=True, text=True,
        )
        if result.returncode == 0:
            status = json.loads(result.stdout).get("status", {})
            phase = status.get("phase", "")
            message = status.get("message", "")
            summary = status.get("summary", {})
            if phase == "Complete":
                if summary.get("total") != machines or summary.get("complete") != machines:
                    die(f"MachineOperation '{name}' completed with unexpected summary: {summary}")
                log(f"  MachineOperation '{name}' completed: {message}")
                return
            if phase == "Failed":
                die(f"MachineOperation '{name}' failed: {message}; summary={summary}")
            if elapsed > 0 and elapsed % 30 == 0:
                log(f"    ({elapsed}s) MachineOperation phase={phase or 'empty'} message={message or 'empty'}")
        elif elapsed > 0 and elapsed % 30 == 0:
            log(f"    ({elapsed}s) MachineOperation '{name}' not found yet")
        time.sleep(1)
    die(f"Timed out waiting for MachineOperation '{name}'")


def run_kubectl_unbounded_operation(args: list[str], log_name: str) -> subprocess.Popen[Any]:
    proc = spawn([str(KUBECTL_UNBOUNDED), "machine", *args], TMPDIR / log_name)
    log(f"  kubectl-unbounded {' '.join(args)} PID={proc.pid}")
    return proc


def wait_process_success(proc: subprocess.Popen[Any], timeout: int) -> None:
    try:
        rc = proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        die(f"Process {proc.args} did not finish within {timeout}s")
    try:
        _procs.remove(proc)
    except ValueError:
        # Process cleanup is best-effort because another cleanup path may have removed it.
        pass
    if rc != 0:
        die(f"Process {proc.args} exited with code {rc}")


def assert_log_contains(path: Path, needle: str) -> None:
    text = path.read_text(encoding="utf-8", errors="replace")
    if needle not in text:
        die(f"Expected {path} to contain {needle!r}")


def assert_isolation_mode_applied() -> None:
    """Check the host recorded the requested isolation mode and, for none, that
    the agent-owned units are active and no nspawn machine exists."""
    log(f"Checking applied isolation mode {SMOKE_ISOLATION!r}")
    code, out, err = guest_exec(
        "grep -h '\"Isolation\"' /etc/unbounded/agent/*-applied-config.json", timeout=30)
    if code != 0 or SMOKE_ISOLATION not in out:
        die(f"applied config does not record Isolation={SMOKE_ISOLATION}: {out.strip()} {err.strip()}")
    if SMOKE_ISOLATION == "none":
        for unit in NONE_UNITS:
            code, out, _ = guest_exec(f"systemctl is-active {unit}", timeout=30)
            if code != 0:
                die(f"{unit} is not active in none mode: {out.strip()}")
        code, out, _ = guest_exec("machinectl list --no-legend 2>/dev/null | wc -l", timeout=30)
        if out.strip() not in ("", "0"):
            die(f"none mode must not run an nspawn machine, machinectl lists: {out.strip()}")


def run_operation_smoke_suite() -> None:
    log("Running bare-metal MachineOperation smoke suite")

    boot_id = get_node_boot_id(NODE_NAME)

    poweroff = create_machine_operation("smoke-host-poweroff", "HostPowerOff")
    wait_machine_operation_complete(poweroff, timeout=600)
    wait_vm_state("shut off", timeout=180)

    poweron = create_machine_operation("smoke-host-poweron", "HostPowerOn")
    wait_machine_operation_complete(poweron, timeout=600)
    wait_vm_state("running", timeout=180)
    wait_k8s_node(NODE_NAME, timeout=300)
    wait_node_boot_id_changed(NODE_NAME, boot_id, timeout=600)
    boot_id = get_node_boot_id(NODE_NAME)

    # By selector: machina-controller creates one operation for the machine
    # and metalman executes it.
    reboot = create_selector_operation("smoke-selector-host-reboot", "HostHardReboot", SITE)
    wait_selector_operation_complete(reboot, machines=1, timeout=600)
    wait_vm_state("running", timeout=180)
    wait_k8s_node(NODE_NAME, timeout=300)
    wait_node_boot_id_changed(NODE_NAME, boot_id, timeout=600)

    if SMOKE_ISOLATION in ("none", "container"):
        # Soft reboot restarts the node stack only. In none mode the node
        # shares the host kernel boot ID, so it must not change. The container
        # mode's boot ID behavior has not been checked on a real node, so only
        # readiness is asserted for it.
        boot_id = get_node_boot_id(NODE_NAME)
        node_reboot = create_machine_operation("smoke-node-reboot", "NodeReboot")
        wait_machine_operation_complete(node_reboot, timeout=600)
        wait_k8s_node(NODE_NAME, timeout=300)
        if SMOKE_ISOLATION == "none" and get_node_boot_id(NODE_NAME) != boot_id:
            die("NodeReboot changed the host boot ID; it must restart only the node stack")


def main() -> None:
    pin_kind_kubeconfig()
    signal.signal(signal.SIGINT, _sigint_handler)
    atexit.register(cleanup)

    log("Cleaning up stale libvirt resources")
    clean_libvirt()

    log("Creating libvirt network")
    net_xml = TMPDIR / "net.xml"
    net_xml.write_text(textwrap.dedent(f"""\
        <network>
          <name>{NET_NAME}</name>
          <forward mode="nat"/>
          <bridge name="virbr-smoke"/>
          <ip address="{SERVER_IP}" netmask="255.255.255.0"/>
        </network>
    """))
    run([*VIRSH, "net-define", str(net_xml)])
    run([*VIRSH, "net-start", NET_NAME])

    # Allow the VM to reach the kind Docker network (Docker's bridge
    # isolation rules block cross-bridge traffic by default).
    log("Adding iptables rules for VM ↔ kind connectivity")
    run(["sudo", "iptables", "-I", "FORWARD", "-i", "virbr-smoke", "-j", "ACCEPT"])
    run(["sudo", "iptables", "-I", "FORWARD", "-o", "virbr-smoke", "-j", "ACCEPT"])
    # Docker may insert a raw PREROUTING DROP rule that blocks non-Docker
    # traffic to its container IPs.  Insert an ACCEPT before it so the VM
    # can reach the kind API server.
    run(["sudo", "iptables", "-t", "raw", "-I", "PREROUTING",
         "-i", "virbr-smoke", "-j", "ACCEPT"])

    # Connect the kind container directly to virbr-smoke so that the VM
    # subnet is *directly reachable* from inside the container.  Kindnet
    # adds routes of the form "10.244.x.0/24 via <nodeIP>"; the kernel
    # rejects these when the gateway is only reachable via an indirect
    # route.  A direct L2 link avoids this.
    log("Attaching kind container to virbr-smoke bridge")
    kind_pid = run(
        ["docker", "inspect", "kind-control-plane", "--format", "{{.State.Pid}}"],
        capture_output=True, text=True,
    ).stdout.strip()
    kind_ip = run(
        ["docker", "inspect", "kind-control-plane",
         "--format", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}"],
        capture_output=True, text=True,
    ).stdout.strip()
    # Clean up any leftover veth from a previous run.
    run_quiet(["sudo", "ip", "link", "delete", "veth-kind-smoke"], check=False)
    # Create a veth pair: host-side attaches to virbr-smoke, container-side
    # gets an IP on the VM subnet.
    run(["sudo", "ip", "link", "add", "veth-kind-smoke", "type", "veth",
         "peer", "name", "eth-smoke"])
    run(["sudo", "ip", "link", "set", "veth-kind-smoke", "master", "virbr-smoke"])
    run(["sudo", "ip", "link", "set", "veth-kind-smoke", "up"])
    # Move the peer into the kind container's network namespace.
    run(["sudo", "ip", "link", "set", "eth-smoke", "netns", kind_pid])
    run(["sudo", "nsenter", "-t", kind_pid, "-n",
         "ip", "addr", "add", f"{KIND_SMOKE_IP}/24", "dev", "eth-smoke"])
    run(["sudo", "nsenter", "-t", kind_pid, "-n",
         "ip", "link", "set", "eth-smoke", "up"])
    configure_kind_control_plane_node_ip("kind-control-plane", KIND_SMOKE_IP)

    # Kindnet's CONTROL_PLANE_ENDPOINT defaults to "kind-control-plane:6443"
    # which is unresolvable from the bare-metal VM (it's not in Docker's DNS).
    # Patch it to use KIND_SMOKE_IP. The API server's TLS cert SANs (set in
    # kind-smoke-config.yaml) only cover this IP, 127.0.0.1, and localhost.
    # Using the Docker bridge IP (kind_ip) would cause TLS verification failures.
    log("Patching kindnet DaemonSet for VM-reachable control plane endpoint")
    patch = json.dumps({
        "spec": {"template": {"spec": {"containers": [{
            "name": "kindnet-cni",
            "env": [
                {"name": "CONTROL_PLANE_ENDPOINT", "value": f"{KIND_SMOKE_IP}:6443"},
            ],
        }]}}}
    })
    kubectl(["-n", "kube-system", "patch", "daemonset", "kindnet",
             "--type=strategic", "-p", patch])
    configure_kind_kube_proxy_apiserver(f"https://{KIND_SMOKE_IP}:6443")

    log("Creating UEFI VM (powered off, with TPM)")
    ovmf_vars = TMPDIR / "OVMF_VARS.fd"
    shutil.copy2("/usr/share/OVMF/OVMF_VARS_4M.fd", ovmf_vars)
    disk = str(TMPDIR / "disk.qcow2")
    run_quiet(["qemu-img", "create", "-f", "qcow2", disk, "20G"], check=True)
    run_quiet([
        "virt-install",
        "--connect", "qemu:///system",
        "--name", VM_NAME, "--ram", "4096", "--vcpus", "2",
        "--disk", f"path={disk},format=qcow2,bus=virtio",
        "--network", f"network={NET_NAME},mac={MAC_ADDRESS}",
        "--boot", f"uefi,loader=/usr/share/OVMF/OVMF_CODE_4M.fd,nvram={ovmf_vars},hd,network",
        "--tpm", "backend.type=emulator,backend.version=2.0",
        "--serial", f"unix,path={SERIAL_SOCK},mode=bind",
        "--channel", f"unix,path={QGA_SOCK},mode=bind,target.type=virtio,target.name=org.qemu.guest_agent.0",
        "--os-variant", "generic",
        "--noautoconsole", "--noreboot", "--import",
    ], check=True)
    run_quiet([*VIRSH, "destroy", VM_NAME])

    log("Starting serial console forwarding")
    console_thread = threading.Thread(
        target=forward_console, args=(SERIAL_SOCK,), daemon=True,
    )
    console_thread.start()

    log("Starting recording Redfish fixture")
    run_quiet([
        "openssl", "req", "-x509", "-newkey", "rsa:2048",
        "-keyout", str(TMPDIR / "redfish.key"),
        "-out", str(TMPDIR / "redfish.crt"),
        "-days", "1", "-nodes",
        "-subj", "/CN=metalman-redfish-fixture",
        "-addext", "subjectAltName=IP:127.0.0.1",
    ], check=True)
    redfish_url = f"https://127.0.0.1:{REDFISH_PORT}"
    proc = spawn([
        sys.executable, str(REPO_ROOT / "hack" / "metalman-redfish-fixture.py"),
        "--domain", VM_NAME, "--mac", MAC_ADDRESS,
        "--bind", "127.0.0.1", "--port", str(REDFISH_PORT),
        "--cert", str(TMPDIR / "redfish.crt"),
        "--key", str(TMPDIR / "redfish.key"),
        "--record", str(TMPDIR / "redfish.jsonl"),
        "--username", "", "--password", "smoke",
        "--manage-boot-order",
    ], TMPDIR / "redfish.log")
    log(f"  Redfish fixture PID={proc.pid}")
    time.sleep(2)
    check_procs()

    # Start Go builds in the background so they overlap with Kubernetes
    # setup and Docker image builds.  Both targets share the Go build
    # cache, so concurrent compilation is safe and efficient.
    # stdout/stderr are inherited so build output streams to the CI log
    # in real-time.
    log("Rendering machina and net manifests")
    run(["make", "machina-manifests", "net-manifests"], cwd=str(REPO_ROOT))

    log("Building metalman, machina, kubectl-unbounded, and unbounded-agent (parallel)")
    go_builds: list[tuple[str, subprocess.Popen[Any]]] = [
        ("machina", subprocess.Popen(
            ["go", "build", "-o", str(MACHINA_BINARY), "./cmd/machina"],
            cwd=str(REPO_ROOT),
        )),
        ("metalman", subprocess.Popen(
            ["go", "build", "-o", str(BINARY), "./cmd/metalman"],
            cwd=str(REPO_ROOT),
        )),
        ("unbounded-agent", subprocess.Popen(
            ["go", "build", "-o", str(AGENT_BINARY), "./cmd/agent"],
            cwd=str(REPO_ROOT),
        )),
        ("kubectl-unbounded", subprocess.Popen(
            ["go", "build", "-o", str(KUBECTL_UNBOUNDED), "./cmd/kubectl-unbounded"],
            cwd=str(REPO_ROOT),
        )),
    ]

    # Kubernetes setup runs while Go builds are in progress.
    log("Cleaning up stale Kubernetes resources")
    run_quiet([KUBECTL, "-n", NODE_NS, "delete", "secret", "bmc-pass"])
    run_quiet([KUBECTL, "delete", f"machineoperations.{API_GROUP}", "--all"])
    run_quiet([KUBECTL, "delete", f"machines.{API_GROUP}", NODE_NAME])
    run_quiet([KUBECTL, "delete", "node", NODE_NAME])
    # Remove stale CRDs so that a version change (e.g. storedVersions
    # referencing an old API version) does not block the fresh apply.
    run_quiet([KUBECTL, "delete", "crd", f"machines.{API_GROUP}"])

    log("Applying deploy manifests (CRDs, namespace, RBAC)")
    kubectl(["apply", "--server-side", "--force-conflicts", "-f", str(REPO_ROOT / "deploy" / "machina" / "rendered" / "01-namespace.yaml")])
    kubectl(["apply", "--server-side", "--force-conflicts", "-f", str(REPO_ROOT / "deploy" / "machina" / "crd")])
    kubectl(["apply", "--server-side", "--force-conflicts", "-f", str(REPO_ROOT / "deploy" / "machina" / "rendered" / "06-metalman-rbac.yaml")])
    # machina-controller turns a selector MachineOperation into one operation
    # per machine, which metalman then executes. It needs its role and the
    # policy that guards the status of selector operations.
    kubectl(["apply", "--server-side", "--force-conflicts", "-f", str(REPO_ROOT / "deploy" / "machina" / "rendered" / "02-rbac.yaml")])
    kubectl(["apply", "--server-side", "--force-conflicts", "-f",
             str(REPO_ROOT / "deploy" / "machina" / "rendered" / "09-machineoperation-parent-status-policy.yaml")])
    # Earlier releases auto-approved any kubelet client CSR from metalman tokens.
    run_quiet([KUBECTL, "delete", "clusterrolebinding", "metalman:node-autoapprove-bootstrap", "--ignore-not-found"], check=True)

    log("Creating Kubernetes resources")
    kubectl(["-n", NODE_NS, "create", "secret", "generic",
             "bmc-pass", "--from-literal=password="])

    log("Starting local OCI registry")
    run_quiet(["docker", "rm", "-f", REGISTRY_CONTAINER])
    run(["docker", "run", "-d", "--name", REGISTRY_CONTAINER,
         "-p", f"{REGISTRY_PORT}:5000", "registry:2"])
    # Wait for the registry to be ready.
    for _ in range(30):
        try:
            import urllib.request
            urllib.request.urlopen(f"http://localhost:{REGISTRY_PORT}/v2/")
            break
        except Exception:
            time.sleep(0.5)
    else:
        die("Local OCI registry did not become ready")

    # Docker images are pre-built
    # by the GitHub Actions workflow using docker/build-push-action with GHA
    # layer caching.  They are already loaded into the local Docker daemon
    # with the correct tags.
    log("Verifying pre-built OCI images are available")
    for name, tag in [("host-ubuntu2404", IMAGE_NAME),
                      ("netboot", NETBOOT_IMAGE_NAME),
                      ("agent-ubuntu2404", AGENT_IMAGE_NAME)]:
        result = subprocess.run(
            ["docker", "image", "inspect", tag],
            capture_output=True, text=True,
        )
        if result.returncode != 0:
            die(f"Pre-built image {tag} not found in local Docker daemon. "
                "Ensure the workflow builds it before running this script.")
        log(f"  {name} image found: {tag}")

    # Wait for Go builds (likely already finished during k8s setup).
    for name, proc in go_builds:
        rc = proc.wait()
        if rc != 0:
            die(f"go build {name} failed (exit code {rc})")
    log("  Go builds finished")

    log("Packaging branch-built unbounded-agent")
    ARTIFACT_DIR.mkdir(parents=True, exist_ok=True)
    with tarfile.open(AGENT_TARBALL, "w:gz") as tar:
        tar.add(AGENT_BINARY, arcname="unbounded-agent")

    log("Starting agent download server")
    proc = spawn([
        sys.executable, "-m", "http.server", str(AGENT_DOWNLOAD_PORT),
        "--bind", SERVER_IP, "--directory", str(ARTIFACT_DIR),
    ], TMPDIR / "agent-download.log")
    log(f"  agent download PID={proc.pid}")
    time.sleep(1)
    check_procs()

    log("Pushing OCI images to local registry")
    run(["docker", "push", IMAGE_NAME])
    run(["docker", "push", NETBOOT_IMAGE_NAME])
    run(["docker", "push", AGENT_IMAGE_NAME])

    # Reclaim disk space consumed by Docker build cache.  The host-ubuntu2404
    # build downloads a ~2 GB Ubuntu cloud image and converts it to raw; the
    # intermediate layers are no longer needed once the images are pushed.
    # Only prune the build cache (not running container images) to avoid
    # disturbing the registry container.
    log("Pruning Docker build cache to free disk space")
    run_quiet(["docker", "builder", "prune", "-af"], check=False)

    server_url = apiserver_url()
    log(f"  API server URL: {server_url}")
    protonode = {
        "apiVersion": API_VERSION,
        "kind": "Machine",
        "metadata": {
            "name": NODE_NAME,
            "labels": {f"{API_GROUP}/site": SITE},
        },
        "spec": {
            "host": {
                "netboot": {
                    "image": IMAGE_NAME,
                    "redfish": {
                        "url": redfish_url,
                        "username": "",
                        "deviceID": VM_NAME,
                        "passwordRef": {"name": "bmc-pass", "key": "password", "namespace": NODE_NS},
                    },
                    "dhcpLeases": [{
                        "mac": MAC_ADDRESS,
                        "ipv4": NODE_IP,
                        "subnetMask": "255.255.255.0",
                        "gateway": GATEWAY,
                        "dns": [DNS_SERVER],
                    }],
                },
            },
            "agent": {
                "image": AGENT_IMAGE_NAME_VM,
                "url": AGENT_DOWNLOAD_URL,
            },
            "kubernetes": {
                "nodeLabels": {NODE_LABEL_KEY: NODE_LABEL_VALUE},
            },
        },
    }
    if SMOKE_ISOLATION:
        protonode["spec"]["isolation"] = SMOKE_ISOLATION
    kubectl(["apply", "-f", "-"], input=json.dumps(protonode).encode(),
            stdout=DEVNULL)
    log("  Resources created")

    log("Starting metalman serve-pxe")
    metalman_kubeconfig = TMPDIR / "metalman-controller.kubeconfig"
    write_service_account_kubeconfig(METALMAN_NAMESPACE, METALMAN_CONTROLLER_SA, metalman_kubeconfig)
    metalman_env = [f"METALMAN_APISERVER_URL={server_url}"]
    metalman_env.append(f"KUBECONFIG={metalman_kubeconfig}")

    proc = spawn([
        "sudo", "env", *metalman_env,
        str(BINARY), "serve-pxe", f"--site={SITE}", f"--bind-address={SERVER_IP}",
        f"--cache-dir={CACHE_DIR}",
        f"--serve-url={SERVE_URL}", "--dhcp-interface=virbr-smoke",
        f"--default-netboot-image={NETBOOT_IMAGE_NAME}",
        "--leader-elect-lease-duration=60s",
        "--leader-elect-renew-deadline=40s",
        "--leader-elect-retry-period=5s",
        *metalman_isolation_args(),
    ], TMPDIR / "serve.log")
    log(f"  serve PID={proc.pid}")

    log("Starting machina-controller")
    machina_kubeconfig = TMPDIR / "machina-controller.kubeconfig"
    write_service_account_kubeconfig(METALMAN_NAMESPACE, MACHINA_CONTROLLER_SA, machina_kubeconfig)
    machina_config = TMPDIR / "machina-config.yaml"
    # metalman's health probe already listens on 8081.
    machina_config.write_text(
        f'apiServerEndpoint: "{server_url}"\n'
        'metricsAddr: "127.0.0.1:18080"\nprobeAddr: "127.0.0.1:18081"\nenableLeaderElection: false\n',
        encoding="utf-8",
    )
    machina_proc = spawn([
        "env", f"KUBECONFIG={machina_kubeconfig}", f"POD_NAMESPACE={METALMAN_NAMESPACE}",
        str(MACHINA_BINARY), "controller", f"--config={machina_config}",
    ], TMPDIR / "machina.log")
    log(f"  machina-controller PID={machina_proc.pid}")

    time.sleep(2)
    check_procs()

    log("Trusting the observed Redfish certificate")
    trust_observed_redfish_certificate()
    wait_machine_condition("RedfishReachable", "True", timeout=300)

    log("Triggering HostReplace through kubectl-unbounded")
    operation_log = TMPDIR / "kubectl-host-replace.log"
    operation_proc = run_kubectl_unbounded_operation(
        ["replace", NODE_NAME, "--force", "--ttl=3600"],
        operation_log.name,
    )

    # Log free space so we can correlate disk exhaustion with VM failures.
    df = subprocess.run(["df", "-h", str(TMPDIR)], capture_output=True, text=True)
    log(f"  Host disk after image builds:\n{df.stdout.strip()}")

    log("Waiting for cloud-init to complete...")
    assert_cloud_init_done(timeout=900)

    wait_process_success(operation_proc, timeout=900)
    assert_log_contains(operation_log, "Cloud-init complete")

    log("Waiting for kubelet to join the cluster...")
    wait_k8s_node(NODE_NAME, timeout=900)
    assert_node_ready(NODE_NAME, timeout=720)
    assert_node_label(NODE_NAME, NODE_LABEL_KEY, NODE_LABEL_VALUE)

    if SMOKE_ISOLATION:
        assert_isolation_mode_applied()

    run_operation_smoke_suite()

    log("")
    log("Smoke test PASSED")


if __name__ == "__main__":
    main()
