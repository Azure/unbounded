# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""Join the existing Ubuntu VM without running the development controller suite."""

from ipaddress import ip_network
import json
import os
from pathlib import Path
import sys
import tarfile
import tempfile

from compatibility import AGENT, check_digest, sha256
from release_pair import (CONTROL, CONTROL_POOL, GATEWAY, GW_IP, GW_NODE, KIND_POOL,
                          SYSTEM, VM_IP, INITIAL_GATEWAY_POOL, kubectl, require, run)


def guest_pool(cidr, worker_pool=None):
    try:
        pool = ip_network(cidr)
    except ValueError:
        raise RuntimeError("invalid guest Pod CIDR") from None
    require(pool.version == 4 and pool.prefixlen == 24 and pool.subnet_of(ip_network("10.244.0.0/16"))
            and str(pool) not in (CONTROL_POOL, KIND_POOL, worker_pool), "unexpected guest Pod CIDR")
    return str(pool)


def set_site_pool(site, pool):
    kubectl("patch", "sites.unbounded-cloud.io/" + site, "--type=json", "-p", json.dumps([
        {"op": "test", "path": "/spec/podCidrAssignments/0/assignmentEnabled", "value": False},
        {"op": "replace", "path": "/spec/podCidrAssignments/0/cidrBlocks", "value": [pool]},
    ]))


def reconcile_default_proxy():
    # Site init enables allocation until the setup patch. Net skips disabled
    # Sites but only prunes a proxy when the Site itself disappears.
    site = json.loads(kubectl("get", "sites.unbounded-cloud.io/default", "-o", "json"))
    rules = site["spec"].get("podCidrAssignments") or []
    require(len(rules) == 1 and rules[0].get("assignmentEnabled") is False,
            "default Site allocation must be disabled before proxy cleanup")
    name = "daemonset/unbounded-net-kube-proxy-default"
    raw = kubectl("get", name, "-n", SYSTEM, "--ignore-not-found", "-o", "json")
    if not raw:
        return
    proxy = json.loads(raw)
    labels = proxy["metadata"].get("labels", {})
    require(labels.get("app.kubernetes.io/name") == "unbounded-net-kube-proxy"
            and labels.get("unbounded-cloud.io/site") == "default"
            and all(proxy.get("status", {}).get(key) == 0 for key in
                    ("desiredNumberScheduled", "currentNumberScheduled", "numberMisscheduled"))
            and proxy["spec"]["template"]["spec"].get("nodeSelector") == {
                "unbounded-cloud.io/site": "default", "net.unbounded-cloud.io/kube-proxy": "managed"},
            "unexpected default proxy; refusing setup cleanup")
    kubectl("delete", name, "-n", SYSTEM, "--wait=true", "--timeout=60s", timeout=70)


def bootstrap(cli, config, endpoint, ssh, *, gateway=False):
    source = os.environ["PAIR_SOURCE"]
    plan = cli.parent.parent / "plan.json"
    check_digest(plan, "sha256:" + os.environ["PLAN_DIGEST"])
    binary = cli.parent / AGENT
    check_digest(binary, json.loads(plan.read_text())["releases"][source]["assets"][AGENT])
    remote = "/home/ubuntu/pair-source-agent.tar.gz"
    url = "file://" + remote
    # The Docker IP is reachable from the VM and in the API certificate SANs.
    # Render directly against it so the CLI verifies TLS before emitting a script.
    with tempfile.TemporaryDirectory(dir=Path(config).parent) as folder:
        with tempfile.NamedTemporaryFile(dir=folder, delete=False) as copy:
            copy.write(Path(config).read_bytes())
        run("kubectl", "--kubeconfig", copy.name, "config", "set-cluster", "kind-operator-pair",
            "--server", endpoint)
        script = run(cli, "machine", "manual-bootstrap", GW_NODE if gateway else "operator-pair-vm",
                     "--kubeconfig", copy.name, "--site", "gateway" if gateway else "default",
                     "--agent-version", source, "--agent-url", url, "--node-ip", GW_IP if gateway else VM_IP, timeout=120)
    require(script.startswith("#!/bin/bash\n") and f'"ApiServer": "{endpoint}"' in script
            and f"export AGENT_URL='{url}'" in script.splitlines(), "unexpected bootstrap script or API endpoint")
    # The released shell installer consumes a tarball and verifies AGENT_SHA256
    # before extraction. Wrap the verified raw executable without rebuilding it.
    with tempfile.TemporaryDirectory(dir=Path(config).parent) as folder:
        archive = Path(folder) / "agent.tar.gz"
        with tarfile.open(archive, "w:gz", compresslevel=1) as tar:
            tar.add(binary, arcname="unbounded-agent", recursive=False)
        digest = sha256(archive)
        try:
            run("scp", *ssh[1:-1], archive, f"{ssh[-1]}:{remote}", timeout=180)
            run(*ssh, f"sudo -n env AGENT_SHA256={digest} bash -s", stdin=script + "\n", timeout=1200)
        finally:
            run(*ssh, "rm -f " + remote)


def main():
    sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "agent" / "e2e-kind"))
    import e2e as harness

    gateway = harness.VM_NAME == GW_NODE
    require(harness.KIND_CONTAINER == CONTROL and (harness.VM_NAME, harness.VM_IP) in
            {(GW_NODE, GW_IP), ("operator-pair-vm", VM_IP)}, "unexpected cluster or VM")
    harness.pin_kubeconfig("configure-kind-kube-proxy")
    if not gateway:
        harness.configure_kind_kube_proxy()
    harness.wait_for_cloud_init()
    ssh = ["ssh", *harness.SSH_OPTS, "-o", "ServerAliveInterval=30", harness.SSH_TARGET]
    if gateway:
        run(*ssh, "sysctl", "-n", *[f"net.ipv4.neigh.default.gc_thresh{i}" for i in range(1, 4)])
        route = run(*ssh, "ip", "-4", "route", "get", VM_IP).split()
        require("via" not in route and GW_IP in route, "gateway must reach worker directly on bridge")
    bootstrap(Path(os.environ["RUNNER_TEMP"]) / "verified" / os.environ["PAIR_SOURCE"] / "kubectl-unbounded",
              os.environ["KUBECONFIG"], harness.kind_api_server_url(),
              ssh, gateway=gateway)
    kubectl("wait", "--for=create", "node/" + harness.VM_NAME, "--timeout=300s", timeout=310)
    node = "node/" + harness.VM_NAME
    print(f"Waiting for Kubernetes to allocate a Pod CIDR to {node}", flush=True)
    kubectl("wait", "--for=jsonpath={.spec.podCIDR}", node, "--timeout=180s", timeout=190)
    pool = guest_pool(kubectl("get", node, "-o", "jsonpath={.spec.podCIDR}"),
                      os.environ["PAIR_WORKER_CIDR"] if gateway else None)
    print(f"{node} allocated {pool}", flush=True)
    # Both Sites require an initial range, but Kubernetes can skip or reuse a block.
    if not gateway and pool == INITIAL_GATEWAY_POOL:
        set_site_pool("gateway", "10.244.4.0/24")
    set_site_pool("gateway" if gateway else "default", pool)
    with open(os.environ["GITHUB_ENV"], "a") as env:
        print(("PAIR_GATEWAY_CIDR=" if gateway else "PAIR_WORKER_CIDR=") + pool, file=env)
    if gateway:
        kubectl("label", "node", GW_NODE, GATEWAY + "=true", "--overwrite")
        reconcile_default_proxy()


if __name__ == "__main__":
    try:
        main()
    except RuntimeError as exc:
        raise SystemExit(str(exc)) from None
