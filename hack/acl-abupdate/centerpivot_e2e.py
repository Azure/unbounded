#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""centerpivot's end-to-end test, with nothing faked: two Azure Container Linux VMs join a kind
cluster as Unbounded nodes, through Unbounded's host agent, and centerpivot updates them from a
real Nebraska, through trident-acl-agent and Trident.

    python3 hack/acl-abupdate/centerpivot_e2e.py test

`up` builds and starts everything, joins the VMs, and snapshots them; `run` runs scenarios, each
from that snapshot, with a Nebraska app of its own; `down` removes it all. README.md explains
the setup and each scenario.
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import contextlib
import dataclasses
import datetime
import fcntl
import getpass
import hashlib
import io
import json
import os
import re
import secrets
import shlex
import shutil
import signal
import subprocess
import sys
import tarfile
import threading
import time
import urllib.request
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any
from xml.etree import ElementTree

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import cluster  # noqa: E402
import nebraska  # noqa: E402
import serve  # noqa: E402
from errors import StepError  # noqa: E402

REPO = HERE.parents[1]
STATE = Path(os.environ.get("CP_E2E_STATE_DIR", str(REPO / ".vm" / "centerpivot-e2e")))
STATE_FILE = STATE / "e2e.json"
KUBECONFIG = STATE / "kubeconfig"
BUILD = STATE / "build"
TLS_DIR = STATE / "tls"
RUNS = STATE / "runs"
ABUPDATE = HERE / "abupdate.py"
# The demo's serve records itself in this file, under BUILD, and holds a lock on it while it runs.
FRONT_RECORD = "pivot-front"


def _env_int(name: str, default: int) -> int:
    value = os.environ.get(name, "")
    return int(value) if value.isdigit() else default


VM_MEMORY = _env_int("CP_E2E_VM_MEMORY", 4096)
SSH_PORT = _env_int("CP_E2E_SSH_PORT", 2240)
FRONT_PORT = _env_int("CP_E2E_FRONT_PORT", 8443)
NEBRASKA_PORT = _env_int("CP_E2E_NEBRASKA_PORT", 18000)
KIND_NODE_IMAGE = os.environ.get("CP_E2E_KIND_NODE_IMAGE", "")

SITE = "e2e"
NAMESPACE = "unbounded-system"
WORKLOAD_NAMESPACE = "centerpivot-e2e"
WORKLOAD = "e2e-workload"
WORKLOAD_IMAGE = "mcr.microsoft.com/azurelinux/busybox:1.36"
CA_CONFIGMAP = "centerpivot-e2e-ca"
TRACK = "e2e"
APP_NAME = "acl"
CENTERPIVOT_IMAGE = "localhost/centerpivot:e2e"
MACHINA_IMAGE = "localhost/machina:e2e"
MACHINA_BASE = "docker.io/library/ubuntu:noble"
# The operator, built with version e2e, asks for the images of the components it installs at the
# registry it's given, tagged with its version: so up's machina and centerpivot images.
OPERATOR_IMAGE = "localhost/unbounded-operator:e2e"
IMAGE_REGISTRY = "localhost"
IMAGE_TAG = "e2e"
# How up installs centerpivot and machina: through the operator, as a cluster does, or straight from
# their manifests.
INSTALL_OPERATOR = "operator"
INSTALL_DIRECT = "direct"
# The app of the Site's centerpivot before a scenario names its own: enabled, so the operator
# installs centerpivot, but with no slots, so no node is checked.
PAUSED_APP_ID = "00000000-0000-0000-0000-0000000000e2"
# A label no node has, which keeps net's node DaemonSet off every node.
NO_NET_LABEL = "e2e.unbounded-cloud.io/net"
BOOTSTRAP_GROUP = "system:bootstrappers:unbounded-agent-daemons"
# The agent binary is copied onto each VM, so the URL its Ignition config names is never fetched.
AGENT_URL = "https://unbounded.invalid/unbounded-agent"
SNAPSHOT = "joined"

PREFIX = "centerpivot.unbounded-cloud.io"
MANAGED_LABEL = f"{PREFIX}/managed"
POLICY_SELECTOR = "example.com/worker=acl"
CANARY_LABEL = f"{PREFIX}/canary"
PAUSED_LABEL = f"{PREFIX}/paused"
APP_LABEL = f"{PREFIX}/app"
TRACK_LABEL = f"{PREFIX}/track"
# The labels a scenario, or a person driving the demo, sets on the live Nodes, which each reset
# returns to the ones the nodes joined with.
NODE_LABELS = (MANAGED_LABEL, CANARY_LABEL, PAUSED_LABEL, APP_LABEL, TRACK_LABEL)
UPDATING_TAINT = f"{PREFIX}/updating"
AGENT_INFO = f"{PREFIX}/agent-info"
STATE_ANNOTATION = f"{PREFIX}/state"
REQUEST_ANNOTATION = f"{PREFIX}/update-request"
EXTERNAL_PREFIX = "updates.example.com"
PROTOCOL_KEYS = ("update-request", "update-status", "update-commit-status")
# The annotations that keep Karpenter and the Cluster Autoscaler from removing a node, each with the
# marker that shows centerpivot set it.
AUTOSCALER_PROTECTIONS = (("karpenter.sh/do-not-disrupt", f"{PREFIX}/do-not-disrupt"),
                          ("cluster-autoscaler.kubernetes.io/scale-down-disabled", f"{PREFIX}/scale-down-disabled"))
ALL_PROTECTIONS = sorted(key for pair in AUTOSCALER_PROTECTIONS for key in pair)
TRIDENT_AGENT = "trident-acl-agent.service"
# The MachineConfiguration the VMs' labels come from, as the design asks, rather than the Machines'
# own nodeLabels, and the label its later versions add, so a repave changes nothing else.
MACHINE_CONFIG = "centerpivot-e2e"
CONFIG_VERSION_LABEL = "e2e.unbounded-cloud.io/config-version"
# Marks what the scenarios create, so reset removes it.
E2E_LABEL = "e2e.unbounded-cloud.io/centerpivot"
HOST_AGENT_DROP_IN = f"/etc/systemd/system/{TRIDENT_AGENT}.d/zz-unbounded-centerpivot.conf"
EXTERNAL_DROP_IN = f"/etc/systemd/system/{TRIDENT_AGENT}.d/zzz-external.conf"
EXTERNAL_CONFIG = f"[Service]\nEnvironment=TRIDENT_ACL_AGENT_KUBERNETES_ANNOTATION_PREFIX={EXTERNAL_PREFIX}\n"
# An ACL build tag, which names the build's IMAGE_VERSION: build 20261128.1 is 3.20261128.1.
BUILD_TAG = re.compile(r"\d{8}\.\d+")
UPDATING_PHASES = frozenset({"Checking", "Staging", "Draining", "Finalizing", "Restarting", "Recovering"})
# An update's phases, each with the one that follows it.
UPDATE_PATH = (("Checking", "Staging"), ("Staging", "Draining"), ("Draining", "Finalizing"),
               ("Finalizing", "Restarting"), ("Restarting", "Recovering"), ("Recovering", "Idle"))

# Rollout policy timings: short enough for a test, and within its CRD's budget.
SETTINGS: dict[str, Any] = {
    "maxUnavailable": 1,
    "checkInterval": "2m",
    "updateTimeout": "60m",
    "statusDeadline": "2m",
    "drainDeadline": "4m",
    "restartDeadline": "8m",
    "recoveryDeadline": "5m",
    "settleTime": "30s",
}
# The rebuild scenario's: a repave takes minutes, which the restart deadline, which allows for a Node
# rebuilt during an update, has to cover; the update timeout grows to fit it.
REBUILD_SETTINGS: dict[str, Any] = {"restartDeadline": "20m", "updateTimeout": "75m"}
# Nebraska's group timeout must be at least the Site's updateTimeout.
GROUP_UPDATE_TIMEOUT_MINUTES = 120
# How long one node's update may take here, from its check to its slot given back.
UPDATE_SECONDS = 40 * 60
# How long a repave may take, from deleting the Node to its new Node's registration.
REBUILD_SECONDS = 20 * 60
# Long enough for the scheduler, every 30s, to give a free slot to a due node.
SCHEDULE_SECONDS = 90
SAMPLE_SECONDS = 5
# Tolerate a missed poll, but never miss a whole 30s scheduler interval.
MAX_SAMPLE_GAP = 3 * SAMPLE_SECONDS


# ---------------------------------------------------------------------------------------------
# Output and commands

_log_lock = threading.Lock()


def log(message: str) -> None:
    with _log_lock:
        print(f"[cp-e2e {time.strftime('%H:%M:%S')}] {message}", file=sys.stderr, flush=True)


def die(message: str, code: int = 2) -> None:
    log(f"error: {message}")
    sys.exit(code)


def host_run(cmd: list[str], *, input: str | None = None, timeout: float | None = None, stream: bool = False,
             env: dict[str, str] | None = None, cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    """Run a host command. stream shows its output as it runs, and captures none."""
    try:
        return subprocess.run(cmd, input=input, text=True, timeout=timeout, env=env, cwd=cwd, check=False,
                              capture_output=not stream)
    except subprocess.TimeoutExpired:
        return subprocess.CompletedProcess(cmd, 124, "", f"timed out after {int(timeout or 0)}s")


def must(cmd: list[str], **kwargs: Any) -> str:
    result = host_run(cmd, **kwargs)
    if result.returncode != 0:
        detail = (result.stderr or result.stdout or "").strip()[-1500:]
        raise StepError(f"{shlex.join(cmd[:4])} exited {result.returncode}: {detail}")
    return result.stdout or ""


def parallel(action: Callable[[Any], None], items: list[Any]) -> None:
    """Run action on each item at once, and raise the first failure once all are done."""
    with concurrent.futures.ThreadPoolExecutor(len(items)) as pool:
        errors = [future.exception() for future in [pool.submit(action, item) for item in items]]
    for error in errors:
        if error:
            raise error


def poll(timeout: float, probe: Callable[[], bool], interval: float = 5) -> bool:
    deadline = time.monotonic() + timeout
    while True:
        if probe():
            return True
        if time.monotonic() >= deadline:
            return False
        time.sleep(interval)


def stamp() -> str:
    return datetime.datetime.now().strftime("%Y%m%d-%H%M%S")


# ---------------------------------------------------------------------------------------------
# What the harness writes to the cluster


def parse_duration(text: str) -> int:
    """Seconds in a duration as the Site takes them, such as 1h5m or 30s."""
    match = re.fullmatch(r"(?:(\d+)h)?(?:(\d+)m)?(?:(\d+)s)?", text)
    if not text or not match:
        raise StepError(f"{text!r} isn't a duration such as 1h5m or 30s")
    hours, minutes, seconds = (int(part or 0) for part in match.groups())
    return hours * 3600 + minutes * 60 + seconds


def budget_problem(settings: dict[str, Any]) -> str:
    """Why the settings break the rollout budget, or "": every update ends its Nebraska grant 10m
    before updateTimeout, so the agent's 20m stage and 10m finalize, each with statusDeadline, the
    drain, and the restart must fit in it (designs/centerpivot.md, section 4.8)."""
    status = parse_duration(settings["statusDeadline"])
    need = 40 * 60 + 2 * status + parse_duration(settings["drainDeadline"]) + parse_duration(settings["restartDeadline"])
    timeout = parse_duration(settings["updateTimeout"])
    return "" if timeout >= need else f"updateTimeout {settings['updateTimeout']} is shorter than the {need // 60}m it needs"


def allowed_sources(server: str, app_ids: list[str]) -> str:
    """The node admission policy's allowedSources: the JSON fragments that name the Nebraska URL and
    each app ID in an update request, as a CEL list of pairs. The operator component sets the same."""
    pairs = [[f'"server":{json.dumps(server)}', f'"appId":{json.dumps(app_id)}'] for app_id in app_ids]
    return "[" + ", ".join(f"[{json.dumps(a)}, {json.dumps(b)}]" for a, b in pairs) + "]"


def allows_source(policy: dict[str, Any] | None, server: str, app_id: str) -> bool:
    """Whether the node admission policy lets update requests name server and app_id: whether the
    operator has rendered them into its allowedSources, from a Site that enables centerpivot."""
    pair = allowed_sources(server, [app_id])[1:-1]
    variables = ((policy or {}).get("spec") or {}).get("variables") or []
    return any(v.get("name") == "allowedSources" and pair in v.get("expression", "") for v in variables)


def component_overrides() -> dict[str, Any]:
    """The operator's workload overrides for the cluster. The images up builds are loaded into the
    nodes, not pulled. net, the dataplane the operator installs for any Site, doesn't run: kindnet
    and the bridge carry the pods' traffic, and net's images aren't built. With no net controller
    serving, the operator holds back the API registrations that would send requests to it."""
    def pulled_if_absent(component: str, kind: str, name: str, container: str) -> dict[str, Any]:
        return {"component": component, "kind": kind, "name": name, "patch": {"spec": {"template": {"spec": {
            "containers": [{"name": container, "imagePullPolicy": "IfNotPresent"}]}}}}}

    document = {"apiVersion": "overrides.unbounded-cloud.io/v1alpha1", "overrides": [
        pulled_if_absent("machina", "Deployment", "machina-controller", "machina-controller"),
        pulled_if_absent("centerpivot", "Deployment", "centerpivot", "centerpivot"),
        pulled_if_absent("centerpivot", "DaemonSet", "centerpivot-node-info", "node-info"),
        {"component": "net", "kind": "Deployment", "name": "unbounded-net-controller", "patch": {"spec": {"replicas": 0}}},
        {"component": "net", "kind": "DaemonSet", "name": "unbounded-net-node",
         "patch": {"spec": {"template": {"spec": {"nodeSelector": {NO_NET_LABEL: "run"}}}}}},
    ]}
    # JSON is YAML, and has none of the forms the operator's strict parsing rejects.
    return {"apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "unbounded-component-overrides", "namespace": NAMESPACE},
            "data": {"e2e.yaml": json.dumps(document, indent=1)}}


def helm_pin(makefile: str) -> tuple[str, str]:
    """The Helm version the Makefile pins, and the SHA-256 of its linux-amd64 archive."""
    version = re.search(r"^HELM_VERSION \?= (\S+)$", makefile, re.MULTILINE)
    sha = re.search(r"linux-amd64\)\s*\n\s*HELM_SHA256 := ([0-9a-f]{64})", makefile)
    if not version or not sha:
        raise StepError("the Makefile pins no Helm version, or no linux-amd64 checksum for it")
    return version.group(1), sha.group(1)


def joined_labels(record: dict[str, Any]) -> dict[str, str | None]:
    """A merge patch of the labels a scenario or the demo may change on a Node, back to the ones the
    nodes joined with: their MachineConfiguration's, or, for an environment from before the harness
    gave them one, the managed label alone. Those set stay, and the rest are removed."""
    joined = (record.get("configuration") or {}).get("nodeLabels") or {MANAGED_LABEL: "true"}
    return {label: joined.get(label) for label in NODE_LABELS}


def site_manifest(spec: cluster.ClusterSpec, center_pivot: dict[str, Any]) -> dict[str, Any]:
    return {
        "apiVersion": "unbounded-cloud.io/v1alpha3",
        "kind": "Site",
        "metadata": {"name": SITE},
        "spec": {
            "nodeCidrs": [f"{spec.subnet}.0/24"],
            # kindnet gives pods their addresses; the Site only needs a range.
            "podCidrAssignments": [{"cidrBlocks": ["10.244.0.0/16"], "assignmentEnabled": False}],
            "manageCniPlugin": False,
            # The components an operator would install for the Site that the test doesn't need, and
            # whose images up doesn't build.
            "components": {"centerPivot": center_pivot, "gantry": {"enabled": False},
                           "tokenRefresher": {"enabled": False}},
        },
    }


def machine_configuration(node_labels: dict[str, str]) -> dict[str, Any]:
    """The VMs' MachineConfiguration: only the labels, so a new version changes nothing else, and it
    takes effect when the Node is deleted."""
    return {"apiVersion": "unbounded-cloud.io/v1alpha3", "kind": "MachineConfiguration",
            "metadata": {"name": MACHINE_CONFIG, "labels": {E2E_LABEL: "true"}},
            "spec": {"updateStrategy": {"type": "OnDelete"},
                     "template": {"kubernetes": {"nodeLabels": dict(node_labels)}}}}


def machine_operation(name: str, machine: str, kind: str, *, suspend: bool = False) -> dict[str, Any]:
    """A MachineOperation on one Machine: suspended, it's held as a selector rollout holds the ones
    whose turn hasn't come."""
    spec: dict[str, Any] = {"machineRef": machine, "operationKind": kind}
    if suspend:
        spec["suspend"] = True
    return {"apiVersion": "unbounded-cloud.io/v1alpha3", "kind": "MachineOperation",
            "metadata": {"name": name, "labels": {E2E_LABEL: "true"}}, "spec": spec}


def configuration_version(versions: dict[str, Any], node_labels: dict[str, str]) -> int:
    """The highest number among the VMs' MachineConfigurationVersions whose labels are node_labels,
    or 0 without one."""
    numbers = [item["spec"]["version"] for item in versions.get("items", [])
               if ((item.get("spec", {}).get("template") or {}).get("kubernetes") or {}).get("nodeLabels") == node_labels]
    return max(numbers, default=0)


def update_id(request: str) -> str:
    """The nodeUpdateId of an update request annotation's value, or "" without one."""
    with contextlib.suppress(json.JSONDecodeError, AttributeError):
        return json.loads(request).get("nodeUpdateId", "") if request else ""
    return ""


def image_version(row: dict[str, Any]) -> str:
    """The IMAGE_VERSION of a COSI `abupdate.py image list` shows: its metadata's, or, since ACL's
    builds leave it out of the metadata so far, the one its tag names, or "" without either. up
    checks the base's against each VM it boots, and the scenarios the update's against each node
    they update."""
    if row.get("imageVersion"):
        return str(row["imageVersion"])
    return f"3.{row['tag']}" if BUILD_TAG.fullmatch(str(row.get("tag", ""))) else ""


def later_version(version: str) -> str:
    """A version Nebraska orders after version, for a package no node installs: its patch number,
    a build's number that day, plus 1000."""
    core = version.split("+", 1)[0].split("-", 1)[0]
    parts = core.split(".")
    if len(parts) != 3 or not all(part.isdigit() for part in parts):
        raise StepError(f"{version!r} isn't a semver version")
    return f"{parts[0]}.{parts[1]}.{int(parts[2]) + 1000}"


def center_pivot(server: str, app_id: str, settings: dict[str, Any]) -> dict[str, Any]:
    return {"name": SITE, "nebraskaURL": server, "caConfigMap": CA_CONFIGMAP,
            "apps": [{"name": APP_NAME, "appID": app_id, "defaultTrack": TRACK}], **settings}


def bootstrap_token_secret(token_id: str, token_secret: str, expires: str) -> dict[str, Any]:
    """A bootstrap token kubectl-unbounded finds by the Site's label. Its extra group lets machina
    approve the agent daemon's certificate."""
    def b64(value: str) -> str:
        return base64.b64encode(value.encode()).decode()

    return {
        "apiVersion": "v1", "kind": "Secret", "type": "bootstrap.kubernetes.io/token",
        "metadata": {"name": f"bootstrap-token-{token_id}", "namespace": "kube-system",
                     "labels": {"unbounded-cloud.io/site": SITE}},
        "data": {"token-id": b64(token_id), "token-secret": b64(token_secret), "expiration": b64(expires),
                 "usage-bootstrap-authentication": b64("true"), "usage-bootstrap-signing": b64("true"),
                 "auth-extra-groups": b64(BOOTSTRAP_GROUP)},
    }


def workload_manifests(replicas: int) -> list[dict[str, Any]]:
    """Start with a replica on each worker. Exclude tainted workers from the spread calculation
    during drain so the other worker can take both replicas under the PodDisruptionBudget."""
    labels = {"app.kubernetes.io/name": WORKLOAD}
    return [
        {"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": WORKLOAD_NAMESPACE}},
        {"apiVersion": "apps/v1", "kind": "Deployment",
         "metadata": {"name": WORKLOAD, "namespace": WORKLOAD_NAMESPACE},
         "spec": {"replicas": replicas, "selector": {"matchLabels": labels}, "template": {
             "metadata": {"labels": labels},
             "spec": {
                 "terminationGracePeriodSeconds": 2,
                 "affinity": {
                     "nodeAffinity": {"requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": [
                         {"matchExpressions": [{"key": MANAGED_LABEL, "operator": "In", "values": ["true"]}]}]}},
                 },
                 "topologySpreadConstraints": [{"maxSkew": 1, "topologyKey": "kubernetes.io/hostname",
                                                "whenUnsatisfiable": "DoNotSchedule", "nodeTaintsPolicy": "Honor",
                                                "nodeAffinityPolicy": "Honor", "labelSelector": {"matchLabels": labels}}],
                 "containers": [{"name": "sleep", "image": WORKLOAD_IMAGE, "command": ["sleep", "infinity"]}],
             }}}},
        {"apiVersion": "policy/v1", "kind": "PodDisruptionBudget",
         "metadata": {"name": WORKLOAD, "namespace": WORKLOAD_NAMESPACE},
         "spec": {"minAvailable": 1, "selector": {"matchLabels": labels}}},
    ]


def ignition_payload(doc: dict[str, Any], local_api_server: str, api_server: str) -> dict[str, Any]:
    """What a VM needs of the Ignition config kubectl-unbounded renders, delivered over SSH as e2e.py's
    reinstall does: the agent's config, its binary's path, and the bootstrap unit. The config's API
    server is the kubeconfig's loopback one, which the VMs reach at api_server instead."""
    files: dict[str, dict[str, Any]] = {}
    binary = ""
    for item in doc.get("storage", {}).get("files", []):
        source = item.get("contents", {}).get("source", "")
        if source.startswith("data:"):
            files[item["path"]] = {"mode": int(item.get("mode", 0o644)),
                                   "content": base64.b64decode(source.partition(",")[2]).decode()}
        elif item["path"].endswith("/unbounded-agent"):
            binary = item["path"]
    config_path = "/etc/unbounded/agent/config.json"
    if config_path not in files or not binary:
        raise StepError(f"the Ignition config has no agent config or binary: {sorted(files)}, {binary!r}")
    config = json.loads(files[config_path]["content"])
    # The Site has no Gantry. The host agent needs its own opt-out.
    config["Gantry"] = {**(config.get("Gantry") or {}), "Disabled": True}
    kubelet = config["Kubelet"]
    kubelet["ApiServer"] = kubelet["ApiServer"].replace(local_api_server, api_server)
    if kubelet["ApiServer"] != api_server:
        raise StepError(f"the agent config's API server is {kubelet['ApiServer']}, not {api_server}")
    units = [unit for unit in doc.get("systemd", {}).get("units", []) if unit.get("contents")]
    bootstrap = [unit for unit in units if "unbounded-agent" in unit["name"]]
    if len(bootstrap) != 1:
        raise StepError(f"the Ignition config's units are {[unit['name'] for unit in units]}, not one bootstrap unit")
    return {"config_path": config_path, "config": json.dumps(config, indent=2),
            "config_mode": files[config_path]["mode"], "binary": binary,
            "unit": bootstrap[0]["name"], "unit_contents": bootstrap[0]["contents"]}


# ---------------------------------------------------------------------------------------------
# What the harness reads from the cluster


def state_of(machine: dict[str, Any] | None) -> dict[str, Any]:
    """A Machine's centerpivot state; a Machine without one is Idle."""
    value = ((machine or {}).get("metadata", {}).get("annotations") or {}).get(STATE_ANNOTATION)
    if value is None:
        return {"phase": "Idle"}
    with contextlib.suppress(json.JSONDecodeError):
        state = json.loads(value)
        if isinstance(state, dict) and state.get("phase"):
            return state
    return {"phase": "Unreadable", "raw": value}


def node_view(node: dict[str, Any] | None, machine: dict[str, Any] | None, *, busy: bool = False,
              trident_prefix: str = PREFIX) -> dict[str, Any]:
    """What a sample keeps of a node: its phase, and what centerpivot and the agent wrote."""
    annotations = ((node or {}).get("metadata", {}).get("annotations")) or {}
    labels = (node or {}).get("metadata", {}).get("labels") or {}
    try:
        info = json.loads(annotations.get(AGENT_INFO, "{}"))
    except json.JSONDecodeError:
        info = {}
    if not isinstance(info, dict):
        info = {}
    taints = ((node or {}).get("spec", {}).get("taints")) or []
    state = state_of(machine)
    return {
        "phase": state.get("phase", ""),
        "reason": state.get("reason", ""),
        "targetVersion": state.get("targetVersion", ""),
        "attempts": state.get("attempts", 0),
        "lastCheck": state.get("lastCheck", ""),
        "managed": labels.get(MANAGED_LABEL) == "true",
        "canary": labels.get(CANARY_LABEL) == "true",
        "paused": labels.get(PAUSED_LABEL) == "true",
        "heldApp": state.get("heldApp", ""),
        "grant": state.get("grant") is not None,
        "confirm": state.get("confirm") is not None,
        "endGrant": state.get("endGrant") is not None,
        "workloads": len(state.get("workloads") or []),
        "keepTaint": state.get("keepTaint", False),
        "keepSlot": state.get("keepSlot", False),
        "busy": busy,
        "deleting": bool((machine or {}).get("metadata", {}).get("deletionTimestamp")),
        "uid": (node or {}).get("metadata", {}).get("uid", ""),
        "exists": node is not None,
        "ready": cluster.condition(node, "Ready").get("status") == "True",
        "cordoned": bool((node or {}).get("spec", {}).get("unschedulable")),
        "tainted": any(t.get("key") == UPDATING_TAINT for t in taints),
        "version": info.get("currentVersion", ""),
        "machineId": info.get("machineId", ""),
        "request": annotations.get(f"{trident_prefix}/update-request", ""),
        "defaultProtocolKeys": [key for key in PROTOCOL_KEYS if f"{PREFIX}/{key}" in annotations],
        "protections": protections_on(node),
    }


def protections_on(node: dict[str, Any] | None) -> list[str]:
    """Which of the annotations that keep autoscalers from removing it, and their markers, the
    Node carries as "true", the only value the autoscalers honor."""
    annotations = ((node or {}).get("metadata", {}).get("annotations")) or {}
    return [key for key in ALL_PROTECTIONS if annotations.get(key) == "true"]


def unprotected(node: dict[str, Any] | None) -> bool:
    """Whether the Node exists, and carries none of those annotations or markers, whatever their
    values."""
    annotations = ((node or {}).get("metadata", {}).get("annotations")) or {}
    return node is not None and not any(key in annotations for key in ALL_PROTECTIONS)


def sample_of(names: list[str], nodes: dict[str, Any], machines: dict[str, Any],
              deployment: dict[str, Any] | None, operations: dict[str, Any] | None = None,
              trident_prefix: str = PREFIX) -> dict[str, Any]:
    by_node = {item["metadata"]["name"]: item for item in nodes.get("items", [])}
    by_machine = {item["metadata"]["name"]: item for item in machines.get("items", [])}
    busy = {op["spec"].get("machineRef") for op in (operations or {}).get("items", [])
            if not op["spec"].get("suspend") and (op.get("status") or {}).get("phase") not in ("Complete", "Failed")}
    available = None
    if deployment is not None:
        available = int((deployment.get("status") or {}).get("availableReplicas") or 0)
    return {"time": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
            "nodes": {name: node_view(by_node.get(name), by_machine.get(name), busy=name in busy,
                                      trident_prefix=trident_prefix)
                      for name in names},
            "available": available}


def phase_counts(text: str, site: str) -> dict[tuple[str, str], float]:
    """centerpivot_phase_seconds' counts for the Site, by phase and the phase that followed, from
    Prometheus's text format."""
    counts: dict[tuple[str, str], float] = {}
    prefix = "centerpivot_phase_seconds_count{"
    for line in text.splitlines():
        if not line.startswith(prefix):
            continue
        labels_text, _, value = line[len(prefix):].rpartition("} ")
        labels = dict(re.findall(r'(\w+)="([^"]*)"', labels_text))
        if labels.get("policy") == site:
            key = (labels.get("phase", ""), labels.get("next", ""))
            counts[key] = counts.get(key, 0) + float(value)
    return counts


def blocked_reasons(text: str, site: str) -> set[str]:
    """Why centerpivot_updates_blocked says the Site's updates aren't starting, from Prometheus's
    text format."""
    reasons: set[str] = set()
    prefix = "centerpivot_updates_blocked{"
    for line in text.splitlines():
        if not line.startswith(prefix):
            continue
        labels_text, _, value = line[len(prefix):].rpartition("} ")
        labels = dict(re.findall(r'(\w+)="([^"]*)"', labels_text))
        if labels.get("policy") == site and float(value) > 0:
            reasons.add(labels.get("reason", ""))
    return reasons


def blocked_canary(text: str, app_name: str, version: str) -> bool:
    """The same scheduler reports this rollout's one visible node and a due node blocked
    by unavailability. The paused Site can report the latter alone, even on an old leader."""
    if "unavailable" not in blocked_reasons(text, SITE):
        return False
    counts = []
    for line in text.splitlines():
        if line.startswith("centerpivot_nodes{"):
            fields, _, count = line.rpartition("} ")
            labels = dict(re.findall(r'(\w+)="([^"]*)"', fields))
            if labels.get("policy") == SITE and float(count) > 0:
                counts.append((labels.get("app"), labels.get("version"), float(count)))
    return counts == [(app_name, version, 1)]


def updated(view: dict[str, Any], target: str) -> bool:
    """Whether the node finished an update to target. Its reason doesn't say so for long: the next
    check, a check interval later, writes its own."""
    return view["ready"] and view["phase"] == "Idle" and view["version"] == view["targetVersion"] == target


def settled_hold(view: dict[str, Any]) -> bool:
    """Whether the node is held with nothing left to finish: no grant, check, or grant to end, and
    no moved workloads to recover, so clearing the hold forgets nothing."""
    return (view["phase"] == "Held" and not view["grant"] and not view["confirm"] and not view["endGrant"]
            and view["workloads"] == 0)


def caught_staging(name: str, sample: dict[str, Any], target: str) -> bool:
    """Whether the node is staging an update whose request it has. One past Staging can't be
    caught there any more, so waiting longer is pointless."""
    view = sample["nodes"][name]
    if view["phase"] in UPDATING_PHASES - {"Checking", "Staging"} or updated(view, target):
        raise StepError(f"{name} went past Staging, to {view['phase']}, before the harness could act on it")
    return view["phase"] == "Staging" and bool(update_id(view["request"]))


def happened_since(event: dict[str, Any], since: datetime.datetime) -> bool:
    """Whether an Event, as kubectl lists it, happened at or after since, including a repeat of
    an earlier one."""
    times = [event.get(key) for key in ("eventTime", "lastTimestamp", "firstTimestamp")]
    times.append((event.get("series") or {}).get("lastObservedTime"))
    return any(datetime.datetime.fromisoformat(time.replace("Z", "+00:00")) >= since for time in times if time)


def operations_seen(samples: list[dict[str, Any]], name: str) -> set[str]:
    """The operations of the requests centerpivot wrote on the node. A request stays until the
    next, so one whose phase passed between two samples still shows."""
    found = set()
    for sample in samples:
        request = sample["nodes"][name]["request"]
        with contextlib.suppress(json.JSONDecodeError, AttributeError):
            found.add(json.loads(request).get("operation", "") if request else "")
    return found - {""}


def most_updating(samples: list[dict[str, Any]]) -> int:
    """The most nodes updating at once in any sample."""
    return max((sum(view["phase"] in UPDATING_PHASES for view in sample["nodes"].values()) for sample in samples),
               default=0)


def unavailable(view: dict[str, Any]) -> bool:
    """A node uses at most one slot, even if several reasons apply. A stopped update can
    still have workloads recovering, and a held node may still be drained."""
    return (view["phase"] in UPDATING_PHASES or view["workloads"] > 0 or view["tainted"]
            or (view["phase"] == "Held" and (view["keepTaint"] or view.get("keepSlot"))) or not view["ready"]
            or view["cordoned"] or view["deleting"] or view["busy"])


def drain_problems(samples: list[dict[str, Any]], name: str) -> list[str]:
    """Check both protections from drain through recovery, including a stopped update's
    workloads and any hold. A phase change inside that window grants no new grace."""
    def protected(view: dict[str, Any]) -> bool:
        return (view["phase"] in ("Draining", "Finalizing", "Restarting", "Recovering", "Held")
                or view["workloads"] > 0)

    problems = []
    observed = False
    views = [sample["nodes"][name] for sample in samples]
    for i, view in enumerate(views):
        if not protected(view):
            continue
        entering = i == 0 or not protected(views[i - 1])
        leaving = i + 1 < len(views) and not protected(views[i + 1])
        # Separate reads can straddle the Node patch at either edge. Never excuse a
        # partial patch or missing protection once the Node itself shows the taint.
        if not view["tainted"] and not view["protections"] and (entering or leaving):
            continue
        draining = view["phase"] == "Draining"
        if draining and view["tainted"]:
            observed = True
        if (draining and not entering and not view["tainted"]) or view["protections"] != ALL_PROTECTIONS:
            problems.append(f"{samples[i]['time']}: {view['phase']}, tainted={view['tainted']}, "
                            f"protections={view['protections']}")
    return problems if observed else ["no tainted drain observed"]


def phases_seen(samples: list[dict[str, Any]], name: str) -> list[str]:
    """The node's phases, in order, each once per stretch."""
    seen: list[str] = []
    for sample in samples:
        phase = sample["nodes"][name]["phase"]
        if not seen or seen[-1] != phase:
            seen.append(phase)
    return seen


def rebuilt_uid(node: dict[str, Any] | None, name: str) -> str:
    """The UID of the Node a rebuild the harness made registered for name: one with the rebuild's
    configuration label. Later resets restore the joined snapshot's annotations and taints on it,
    and still refuse a Node replaced any other way."""
    metadata = (node or {}).get("metadata") or {}
    if (metadata.get("name") != name or not metadata.get("uid")
            or (metadata.get("labels") or {}).get(CONFIG_VERSION_LABEL) != "rebuilt"):
        raise StepError(f"{name}'s new Node hasn't registered with its rebuild's configuration")
    return str(metadata["uid"])


def report_grants(exchanges: list[dict[str, Any]], machine_id: str) -> list[str]:
    """The versions Nebraska granted the node, in the front's Omaha exchanges, in answer to the
    agent's report that an update finished: a request carrying both the completed-after-restart event
    and an update check, which only the agent sends. centerpivot's checks carry no event, and its
    reports no check."""
    granted: list[str] = []
    for exchange in exchanges:
        try:
            request = ElementTree.fromstring(exchange.get("request", "").encode())
            response = ElementTree.fromstring(exchange.get("response", "").encode())
        except ElementTree.ParseError:
            continue
        app = request.find("app")
        if app is None or app.get("machineid") != machine_id or app.find("updatecheck") is None:
            continue
        if not any(event.get("eventtype") == "3" and event.get("eventresult") == "2" for event in app.findall("event")):
            continue
        check = response.find("app/updatecheck")
        manifest = response.find("app/updatecheck/manifest")
        if check is not None and check.get("status") == "ok" and manifest is not None:
            granted.append(manifest.get("version", ""))
    return granted


# ---------------------------------------------------------------------------------------------
# The VMs


@dataclasses.dataclass(frozen=True)
class VM:
    """One ACL VM, which abupdate.py runs from its own state directory."""

    number: int
    spec: cluster.ClusterSpec

    @property
    def name(self) -> str:
        """The VM's hostname, which is its Machine's and its Node's name too."""
        return f"acl-e2e-{self.number}"

    @property
    def state_dir(self) -> Path:
        return STATE / f"vm{self.number}"

    @property
    def address(self) -> str:
        return self.spec.vm_ip(self.number)

    @property
    def ssh_port(self) -> int:
        return SSH_PORT + self.number

    def abupdate(self, *args: str, timeout: float = 600, stream: bool = False,
                 check: bool = True) -> subprocess.CompletedProcess[str]:
        result = host_run([sys.executable, str(ABUPDATE), *args], timeout=timeout, stream=stream,
                          env={**os.environ, "ACL_AB_STATE_DIR": str(self.state_dir)})
        if check and result.returncode != 0:
            detail = cluster.last_lines((result.stderr or "") + (result.stdout or ""), 12)
            raise StepError(f"{self.name}: abupdate {' '.join(args)} exited {result.returncode}\n{detail}")
        return result

    def popen_abupdate(self, *args: str) -> subprocess.Popen[str]:
        return subprocess.Popen([sys.executable, str(ABUPDATE), *args], text=True, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, env={**os.environ, "ACL_AB_STATE_DIR": str(self.state_dir)})

    def ssh_command(self) -> list[str]:
        return ["ssh", "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR",
                "-o", "ConnectTimeout=10", "-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes",
                "-i", str(self.state_dir / "ssh" / "id_ed25519"), "-p", str(self.ssh_port), "core@127.0.0.1"]

    def ssh(self, command: str, *, input: str | None = None, check: bool = True,
            timeout: float = 120) -> subprocess.CompletedProcess[str]:
        result = host_run([*self.ssh_command(), command], input=input, timeout=timeout)
        if check and result.returncode != 0:
            raise StepError(f"on {self.name}, {command!r} exited {result.returncode}: "
                            f"{cluster.last_lines(result.stderr, 6)}")
        return result

    def copy(self, local: Path, remote: str, *, timeout: float = 600) -> None:
        """Copy a file to the VM, as root, through ssh."""
        with local.open("rb") as source:
            result = subprocess.run([*self.ssh_command(), f"sudo install -D -m 0644 /dev/stdin {shlex.quote(remote)}"],
                                    stdin=source, capture_output=True, timeout=timeout, check=False)
        if result.returncode != 0:
            raise StepError(f"copying {local.name} to {self.name} failed: {result.stderr.decode(errors='replace')[-500:]}")

    def version(self) -> str:
        """The IMAGE_VERSION the VM booted, which trident-acl-agent reports."""
        return self.ssh(". /etc/os-release && echo \"$IMAGE_VERSION\"").stdout.strip()

    def stop_agent(self) -> None:
        self.ssh(f"sudo systemctl mask --runtime --now {TRIDENT_AGENT}")

    def start_agent(self) -> None:
        self.ssh(f"sudo systemctl unmask --runtime {TRIDENT_AGENT} && sudo systemctl start {TRIDENT_AGENT}")

    def trust(self, ca: str) -> None:
        """Trust the harness's CA, as trident's tests do: in the system store, through
        update-ca-trust, and hashed into /etc/pki/tls/certs, which OpenSSL reads and update-ca-trust
        doesn't fill. /etc survives A/B updates."""
        anchor = "/etc/pki/ca-trust/source/anchors/centerpivot-e2e.crt"
        self.ssh(f"sudo install -D -m 0644 /dev/stdin {anchor} && sudo update-ca-trust extract && "
                 f"sudo install -m 0644 {anchor} /etc/pki/tls/certs/centerpivot-e2e.pem && "
                 "sudo openssl rehash /etc/pki/tls/certs", input=ca, timeout=180)

    def machines(self) -> list[str]:
        """The node's running nspawn machines, kube1 or kube2: both, while a repave switches."""
        names = self.ssh("sudo machinectl list --no-legend", check=False).stdout.split()
        return [name for name in names if re.fullmatch(r"kube\d", name)]

    def machine(self) -> str:
        """The node's nspawn machine, kube1 or kube2."""
        found = self.machines()
        if not found:
            raise StepError(f"{self.name} runs no node machine")
        return found[0]

    def diagnostics(self, directory: Path) -> None:
        commands = {
            "trident-acl-agent.log": f"sudo journalctl -b -u {TRIDENT_AGENT} --no-pager -n 2000",
            "trident.log": "sudo journalctl -b -u 'trident*' --no-pager -n 2000",
            "unbounded-agent.log": "sudo journalctl -b -u 'unbounded-agent*' --no-pager -n 2000",
            "kubelet.log": "sudo /opt/unbounded/agent/bin/unbounded-agent logs --unit kubelet --lines 1000",
            "host-status.yaml": "sudo trident get status",
            "boots.txt": "journalctl --list-boots --no-pager; . /etc/os-release; "
                         "echo VERSION_ID=$VERSION_ID IMAGE_VERSION=$IMAGE_VERSION",
            "units.txt": f"systemctl status {TRIDENT_AGENT} 'unbounded-agent*' --no-pager -n 0 --all",
        }
        directory.mkdir(parents=True, exist_ok=True)
        for filename, command in commands.items():
            result = self.ssh(command, check=False, timeout=60)
            (directory / filename).write_text((result.stdout or "") + (result.stderr or ""))
        serial = self.state_dir / "serial.log"
        if serial.is_file():
            (directory / "serial.log").write_text(cluster.last_lines(serial.read_text(errors="replace"), 400))


# ---------------------------------------------------------------------------------------------
# The environment


class E2E:
    """Everything up makes: the build, the cluster, Nebraska's pod, and the VMs, with what the
    scenarios need to know of them in STATE_FILE."""

    def __init__(self, spec: cluster.ClusterSpec, record: dict[str, Any]) -> None:
        self.spec = spec
        self.record = record
        # The second rebuild can start while the first finishes in a worker.
        self._record_lock = threading.Lock()
        self.cluster = cluster.Cluster(spec, kubeconfig=KUBECONFIG, work_dir=STATE / "cluster",
                                       run=host_run, log=log)
        self.vms = [VM(number, spec) for number in range(1, spec.vms + 1)]
        self.nebraska = nebraska.Nebraska(name="centerpivot-e2e-nebraska", port=NEBRASKA_PORT,
                                          work_dir=BUILD, run=host_run, log=log)

    @classmethod
    def load(cls) -> E2E:
        if not STATE_FILE.is_file():
            die(f"there's no environment in {STATE}; run `up`")
        record = json.loads(STATE_FILE.read_text())
        return cls(cluster.ClusterSpec.from_dict(record["cluster"]), record)

    def save(self) -> None:
        cluster.write_private(STATE_FILE, json.dumps(self.record, indent=2) + "\n")

    def kubectl(self, *args: str, input: str | None = None, check: bool = True) -> subprocess.CompletedProcess[str]:
        return self.cluster.kubectl(*args, input=input, check=check)

    def kubectl_json(self, *args: str) -> Any:
        return json.loads(self.kubectl(*args, "-o", "json").stdout or "null")

    def apply(self, *objects: dict[str, Any]) -> None:
        self.kubectl("apply", "-f", "-", input=json.dumps({"apiVersion": "v1", "kind": "List", "items": list(objects)}))

    @property
    def api_server(self) -> str:
        return f"https://{self.spec.api_server}"

    @property
    def operator(self) -> bool:
        """Whether up installed centerpivot and machina through the operator. An environment from
        before the harness could has them straight from their manifests."""
        return self.record.get("install", INSTALL_DIRECT) == INSTALL_OPERATOR

    @property
    def trident_prefix(self) -> str:
        return EXTERNAL_PREFIX if self.record.get("externalTrident") else PREFIX

    @property
    def update_url(self) -> str:
        """The Omaha endpoint the scenarios' front serves on the bridge, known before it starts."""
        return f"https://{serve.url_host(self.spec.gateway)}:{FRONT_PORT}{serve.UPDATE_PATH}"

    def paused_policy(self) -> dict[str, Any]:
        """The Site's centerpivot between scenarios, through the operator: on, so the operator keeps
        it installed, with no slots, and an app no node checks."""
        return center_pivot(self.update_url, PAUSED_APP_ID, {**SETTINGS, "maxUnavailable": 0})

    # Building

    def build(self) -> None:
        """The binaries, from this checkout, and the controllers' images. Through the operator, its
        image and its chart too; otherwise machina's and centerpivot's manifests."""
        bin_dir = BUILD / "bin"
        bin_dir.mkdir(parents=True, exist_ok=True)
        linux = {**os.environ, "CGO_ENABLED": "0", "GOOS": "linux", "GOARCH": "amd64"}
        for name, package, env in (("unbounded-agent", "./cmd/agent", linux),
                                   ("kubectl-unbounded", "./cmd/kubectl-unbounded", {**os.environ, "CGO_ENABLED": "0"}),
                                   ("machina", "./cmd/machina", linux),
                                   ("centerpivot", "./cmd/centerpivot", linux)):
            log(f"building {name}")
            must(["go", "build", "-trimpath", "-o", str(bin_dir / name), package], cwd=REPO, env=env, timeout=1800)
        for image, name, base in ((MACHINA_IMAGE, "machina", MACHINA_BASE), (CENTERPIVOT_IMAGE, "centerpivot", "scratch")):
            context = BUILD / "images" / name
            context.mkdir(parents=True, exist_ok=True)
            shutil.copy2(bin_dir / name, context / name)
            (context / "Containerfile").write_text(f"FROM {base}\nCOPY {name} /unbounded/bin/{name}\n"
                                                   f"ENTRYPOINT [\"/unbounded/bin/{name}\"]\n")
            must(["podman", "build", "-q", "-t", image, str(context)], timeout=600)
        if self.operator:
            self.build_operator()
        else:
            self.render("machina", {"Namespace": NAMESPACE, "ControllerImage": MACHINA_IMAGE,
                                    "APIServerEndpoint": self.api_server, "ExperimentalContainerIsolation": "false"})
        self.nebraska.build()

    def build_operator(self) -> None:
        """The operator's image, from its own Containerfile, which renders the manifests of the
        components the operator embeds and builds it as `make` does, with version e2e; and its
        chart, rendered as `kubectl unbounded install` applies it, but with one replica, the image
        loaded rather than pulled, and the API server the VMs reach."""
        log("building unbounded-operator's image; the first build downloads its Go modules")
        must(["podman", "build", "-q", "--build-arg", f"VERSION={IMAGE_TAG}", "-t", OPERATOR_IMAGE,
              "-f", str(REPO / "images" / "unbounded-operator" / "Containerfile"), str(REPO)], timeout=3600)
        chart = REPO / "deploy" / "unbounded-operator" / "chart"
        work = BUILD / "operator-chart"
        shutil.rmtree(work, ignore_errors=True)
        work.mkdir(parents=True)
        # As the Makefile does: --set-file passes the endpoint verbatim.
        (work / "api-server-endpoint").write_text(self.api_server)
        # One replica: with host networking, a second can't share the kind node, and the VMs, where it
        # would go, don't have the operator's image.
        must([helm(), "template", "unbounded-operator", str(chart), "--namespace", NAMESPACE,
              "--values", str(chart / "values-static.yaml"), "--skip-schema-validation",
              "--set-string", f"image.reference={OPERATOR_IMAGE}", "--set-string", "image.pullPolicy=IfNotPresent",
              "--set-string", f"imageRegistry={IMAGE_REGISTRY}",
              "--set-file", f"apiServerEndpoint={work / 'api-server-endpoint'}",
              "--set", "reapLegacyResources=false", "--set", "replicas=1", "--output-dir", str(work / "out")], timeout=600)
        output = BUILD / "manifests" / "unbounded-operator"
        shutil.rmtree(output, ignore_errors=True)
        output.mkdir(parents=True)
        for path in sorted((work / "out" / "unbounded-operator" / "templates").glob("*.yaml")):
            shutil.copy2(path, output / path.name)

    def render(self, component: str, values: dict[str, str]) -> None:
        output = BUILD / "manifests" / component
        shutil.rmtree(output, ignore_errors=True)
        output.mkdir(parents=True)
        must(["go", "run", "./hack/cmd/render-manifests", "--templates-dir", str(REPO / "deploy" / component),
              "--output-dir", str(output), *[arg for key, value in values.items() for arg in ("--set", f"{key}={value}")]],
             cwd=REPO, timeout=600)
        # The images are loaded into the nodes, not pulled.
        for path in output.glob("*.yaml"):
            path.write_text(path.read_text().replace("imagePullPolicy: Always", "imagePullPolicy: IfNotPresent"))

    def manifest(self, component: str, name: str) -> Path:
        return BUILD / "manifests" / component / name

    def images(self) -> dict[str, Any]:
        """The base and the update, fetched into abupdate's cache: the update is what Nebraska
        offers, as its os-release IMAGE_VERSION."""
        vm = self.vms[0]
        vm.abupdate("image", "fetch", timeout=3600, stream=True)
        listing = json.loads(vm.abupdate("--json", "image", "list").stdout)
        tags = {"base": os.environ.get("ACL_AB_BASE_TAG", ""), "update": os.environ.get("ACL_AB_UPDATE_TAG", "")}
        found = {row["tag"]: row for row in listing["images"] if row["kind"] == "cosi"}
        if tags["update"] not in found or tags["base"] not in found:
            raise StepError(f"abupdate has no COSI for {tags}; it lists {sorted(found)}")
        update, base = found[tags["update"]], found[tags["base"]]
        versions = {"base": image_version(base), "update": image_version(update)}
        for name, row in (("base", base), ("update", update)):
            if not versions[name]:
                raise StepError(f"the {name}, {row['tag']}, has no IMAGE_VERSION in its COSI's metadata, and its "
                                "tag doesn't name one, as an ACL build's does")
        if versions["base"] == versions["update"]:
            raise StepError(f"the update's IMAGE_VERSION {versions['update']!r} has to differ from the base's "
                            f"{versions['base']!r}, and be newer")
        return {"tag": update["tag"], "path": update["path"], "sha384": update["metadataSha384"],
                "size": update["size"], "version": versions["update"], "baseVersion": versions["base"],
                "filename": f"acl-{update['tag']}.cosi"}

    # The control plane

    def install_control_plane(self) -> None:
        """Machina, the CRDs, and the bootstrap token's RBAC, and the Site, with centerpivot off:
        through the operator, as a cluster installs them, or as e2e.py installs them."""
        if self.operator:
            self.install_operator()
        else:
            self.kubectl("apply", "-f", str(REPO / "deploy" / "machina" / "crd"))
            self.kubectl("wait", "--for=condition=Established", "crd", "--all", "--timeout=120s")
            for name in ("01-namespace.yaml", "03-config.yaml", "02-rbac.yaml", "05-service.yaml", "04-deployment.yaml",
                         "07-bootstrapper-rbac.yaml"):
                self.kubectl("apply", "-f", str(self.manifest("machina", name)))
        expires = (datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(days=7)).strftime("%Y-%m-%dT%H:%M:%SZ")
        self.apply(bootstrap_token_secret(secrets.token_hex(3), secrets.token_hex(8), expires),
                   site_manifest(self.spec, {"enabled": False}))
        # Through the operator, machina comes with the first Site.
        self.wait_for_workload("deployment", "machina-controller")
        log("machina, the CRDs, the bootstrap token, and Site e2e are in the cluster")

    def install_operator(self) -> None:
        """The operator, from the chart build rendered, which installs the CRDs it owns. Its workload
        overrides are in place before it starts, so its first pass applies them."""
        self.apply({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": NAMESPACE}}, component_overrides())
        for path in sorted((BUILD / "manifests" / "unbounded-operator").glob("*.yaml")):
            self.kubectl("apply", "-f", str(path))
        self.kubectl("-n", NAMESPACE, "rollout", "status", "deployment/unbounded-operator", "--timeout=300s")
        crds = [f"crd/{name}" for name in ("sites.unbounded-cloud.io", "machines.unbounded-cloud.io",
                                           "machineconfigurations.unbounded-cloud.io",
                                           "machineconfigurationversions.unbounded-cloud.io",
                                           "machineoperations.unbounded-cloud.io")]
        if not poll(300, lambda: self.kubectl("get", *crds, check=False).returncode == 0):
            raise StepError("the operator didn't install its CRDs")
        self.kubectl("wait", "--for=condition=Established", *crds, "--timeout=120s")
        log("the operator is installed, with its CRDs")

    def wait_for_workload(self, kind: str, name: str, timeout: float = 300) -> None:
        """Wait for a workload in the namespace to exist, as one the operator applies may not yet,
        and to roll out."""
        if not poll(timeout, lambda: bool(self.kubectl("-n", NAMESPACE, "get", kind, name, "--ignore-not-found").stdout)):
            raise StepError(f"{kind} {NAMESPACE}/{name} wasn't created")
        self.kubectl("-n", NAMESPACE, "rollout", "status", f"{kind}/{name}", f"--timeout={int(timeout)}s")

    def install_policy(self, spec: dict[str, Any], *, operations: bool) -> None:
        policy = {"name": SITE, **spec}
        source = BUILD / "policies.yaml"
        source.write_text(json.dumps({"policies": [policy]}))
        output = BUILD / "manifests" / "policy"
        shutil.rmtree(output, ignore_errors=True)
        installed = self.kubectl_json("-n", NAMESPACE, "get", "configmap", "centerpivot", "--ignore-not-found")
        previous = BUILD / "previous-control.json"
        if installed:
            previous.write_text(installed["data"]["control.json"])
        must(["go", "run", "./cmd/centerpivot/internal/render", "--policies", str(source), "--output-dir", str(output),
              "--image", CENTERPIVOT_IMAGE, "--trident-prefix", self.trident_prefix, "--node-info-selector", POLICY_SELECTOR,
              *(["--retain-sources-from", str(previous)] if installed else []),
              *(["--machine-operations"] if operations else [])], cwd=REPO, timeout=600)
        for path in sorted(output.glob("*.yaml")):
            manifest = path.read_text().replace("imagePullPolicy: Always", "imagePullPolicy: IfNotPresent")
            self.kubectl("apply", "-f", "-", input=manifest)
        self.wait_for_workload("deployment", "centerpivot")
        self.policy(spec)

    def check_machine_only(self) -> None:
        """Before installing the APIs needed to provision workers, exercise the reduced installation."""
        self.apply({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": NAMESPACE}})
        self.kubectl("apply", "-f", str(REPO / "deploy/machina/crd/unbounded-cloud.io_machines.yaml"))
        self.kubectl("wait", "--for=condition=Established", "crd/machines.unbounded-cloud.io", "--timeout=120s")
        node = self.spec.node_container
        self.apply({"apiVersion": "unbounded-cloud.io/v1alpha3", "kind": "Machine",
                    "metadata": {"name": node, "labels": {f"{PREFIX}/policy": SITE}}})
        self.install_policy(self.paused_policy(), operations=False)
        if not poll(120, lambda: "missing_identity" in self.blocked()):
            raise StepError("the Machine-only scheduler didn't account for a Node without worker identity")
        for app in (PAUSED_APP_ID, "unconfigured"):
            request = json.dumps({"server": self.update_url, "appId": app}, separators=(",", ":"))
            result = self.kubectl("annotate", "node", node, f"{self.trident_prefix}/update-request={request}",
                                  "--dry-run=server", f"--as=system:serviceaccount:{NAMESPACE}:centerpivot", check=False)
            if app == PAUSED_APP_ID and result.returncode or app != PAUSED_APP_ID and (
                    not result.returncode or "centerpivot-node-restriction" not in result.stderr):
                raise StepError(f"unexpected admission decision for {app}: {result.stderr}")
        self.kubectl("delete", "machine", node)
        self.kubectl("-n", NAMESPACE, "delete", "daemonset/centerpivot-node-info", "deployment/centerpivot")
        log("Machine-only inventory and admission checks passed before provisioning")

    def install_centerpivot(self, ca: str) -> None:
        """centerpivot, with its image loaded into kind and imported into each VM's containerd, for
        node-info: through the operator, by turning it on, paused, for the Site, or from its
        rendered manifests, as the operator would apply them."""
        must(["podman", "save", "-q", "-o", str(BUILD / "centerpivot-image.tar"), CENTERPIVOT_IMAGE], timeout=600)
        parallel(self.load_centerpivot, self.vms)
        self.apply({"apiVersion": "v1", "kind": "ConfigMap",
                    "metadata": {"name": CA_CONFIGMAP, "namespace": NAMESPACE}, "data": {"ca.crt": ca}})
        if self.operator:
            self.policy(self.paused_policy())
            self.apply(site_manifest(self.spec, {"enabled": True}))
        else:
            self.install_policy(self.paused_policy(), operations=True)
        for vm in self.vms:
            self.kubectl("label", "machine", vm.name, f"{PREFIX}/policy={SITE}")
        self.wait_for_workload("deployment", "centerpivot")
        self.wait_for_workload("daemonset", "centerpivot-node-info")
        log("centerpivot is installed")

    def load_centerpivot(self, vm: VM) -> None:
        """Import centerpivot's image into the containerd of vm's node machine, which doesn't pull
        it: once at up, and again into the new machine a rebuild makes."""
        machine = vm.machine()
        vm.copy(BUILD / "centerpivot-image.tar", f"/var/lib/machines/{machine}/var/tmp/centerpivot-image.tar")
        vm.ssh("sudo /opt/unbounded/agent/bin/unbounded-agent exec -- "
               "ctr -n k8s.io images import /var/tmp/centerpivot-image.tar", timeout=600)
        vm.ssh(f"sudo rm -f /var/lib/machines/{machine}/var/tmp/centerpivot-image.tar")

    def rebuild_intent(self, vm: VM) -> dict[str, Any]:
        record = self.record["nodes"][vm.name]
        intent = record.get("rebuilding")
        if not isinstance(intent, dict) or not record["uid"] or intent.get("uid") != record["uid"]:
            raise StepError(f"{vm.name} is missing or has an unrecognized UID without a matching rebuild intent")
        return intent

    def record_rebuild(self, vm: VM, node: dict[str, Any] | None) -> None:
        """Keep the joined snapshot's settings but bind them to the verified replacement."""
        with self._record_lock:
            record = self.record["nodes"][vm.name]
            intent = self.rebuild_intent(vm)
            if intent.get("restoring"):
                meta = (node or {}).get("metadata") or {}
                labels = meta.get("labels") or {}
                joined = self.record["configuration"]["nodeLabels"]
                expected = {**joined_labels(self.record), **joined}
                uid = meta.get("uid")
                if (meta.get("name") != vm.name or not uid or CONFIG_VERSION_LABEL in labels
                        or joined.get(MANAGED_LABEL) != "true"
                        or any(labels.get(k) != v for k, v in expected.items())):
                    raise StepError(f"{vm.name} hasn't registered with its joined configuration")
            else:
                uid = rebuilt_uid(node, vm.name)
            if uid == record["uid"]:
                raise StepError(f"{vm.name}'s rebuild didn't replace its Node")
            record["uid"] = uid
            del record["rebuilding"]
            self.save()

    def node_for_reset(self, vm: VM, *, restoring: bool = False) -> dict[str, Any] | None:
        """A failed scenario may have ended before the replacement registered. Only a deletion
        we recorded for this VM permits one new UID with the rebuild's configuration."""
        node = self.cluster.node(vm.name)
        record = self.record["nodes"][vm.name]
        meta = (node or {}).get("metadata") or {}
        if meta.get("uid") and meta["uid"] == record["uid"]:
            if record.get("rebuilding"):
                if meta.get("deletionTimestamp"):
                    raise StepError(f"{vm.name}'s old Node is still being deleted; retry reset")
                # The delete failed or never ran. Its intent must not authorize a later replacement.
                with self._record_lock:
                    del record["rebuilding"]
                    self.save()
            return node
        if node is not None:
            self.record_rebuild(vm, node)
            return node
        intent = self.rebuild_intent(vm)
        if restoring and not intent.get("restoring"):
            # Persist before the restored VM can run. A reset interrupted after registration
            # must still recognize the joined labels on its next attempt.
            intent["restoring"] = True
            self.save()
        return None

    def after_rebuild(self, vm: VM, before: str) -> None:
        """Once vm runs only its new machine, give it centerpivot's image, and start its node-info
        pod afresh rather than when its image pull's backoff ends. The repave removes the machine it
        replaced, before, after its new Node is Ready."""
        # A failed switch, image import, or pod deletion must not strand the next reset.
        self.record_rebuild(vm, self.cluster.node(vm.name))

        def switched() -> bool:
            found = vm.machines()
            return len(found) == 1 and found[0] != before

        if not poll(600, switched, 10):
            raise StepError(f"{vm.name} didn't switch from {before} to one new machine: it runs {vm.machines()}")
        self.load_centerpivot(vm)
        self.kubectl("-n", NAMESPACE, "delete", "pods", "-l", "app.kubernetes.io/name=centerpivot-node-info",
                     "--field-selector", f"spec.nodeName={vm.name}", "--ignore-not-found")

    def ensure_node(self, vm: VM) -> None:
        """Register vm's Node again if it's gone, as after a rebuild that didn't finish: kubelet
        registers only when it starts, and the snapshot's kubelet already had. The record then names
        the new Node."""
        record = self.record["nodes"][vm.name]
        before = record["uid"]
        if self.node_for_reset(vm) is None:
            if not record["rebuilding"].get("restoring"):
                raise StepError(f"no snapshot restore recorded for {vm.name}")
            log(f"Node {vm.name} is gone; restarting its kubelet to register it")
            vm.ssh("sudo /opt/unbounded/agent/bin/unbounded-agent exec -- systemctl restart kubelet", timeout=180)
            if not poll(300, lambda: self.node_for_reset(vm) is not None, 5):
                raise StepError(f"Node {vm.name} didn't register again")
        if record["uid"] != before:
            self.cluster.reset_to(vm.name, record, PREFIX)

    def metrics(self) -> list[str]:
        """Each centerpivot pod's metrics, in Prometheus's text format: only the leader's change."""
        pods = self.kubectl_json("-n", NAMESPACE, "get", "pods", "-l", "app.kubernetes.io/name=centerpivot")
        return [self.kubectl("get", "--raw", f"/api/v1/namespaces/{NAMESPACE}/pods/{pod['metadata']['name']}:8080"
                             "/proxy/metrics").stdout for pod in pods["items"]]

    def phase_counts(self) -> dict[tuple[str, str], float]:
        """centerpivot_phase_seconds' counts for Site e2e."""
        total: dict[tuple[str, str], float] = {}
        for text in self.metrics():
            for key, count in phase_counts(text, SITE).items():
                total[key] = total.get(key, 0) + count
        return total

    def blocked(self) -> set[str]:
        """Why centerpivot says policy e2e's updates aren't starting."""
        return set().union(*(blocked_reasons(text, SITE) for text in self.metrics()))

    def policy(self, spec: dict[str, Any]) -> None:
        self.apply({"apiVersion": "v1", "kind": "ConfigMap",
                    "metadata": {"name": "centerpivot-config", "namespace": NAMESPACE},
                    "data": {"policies.yaml": json.dumps({"policies": [spec]})}})

    def policy_settings(self) -> dict[str, Any]:
        cm = self.kubectl_json("-n", NAMESPACE, "get", "configmap", "centerpivot-config")
        return json.loads(cm["data"]["policies.yaml"])["policies"][0]

    def stop_new_updates(self) -> None:
        """Pause reservations without changing sources, grants or deadlines."""
        cm = self.kubectl_json("-n", NAMESPACE, "get", "configmap", "centerpivot-config")
        doc = json.loads(cm["data"]["policies.yaml"])
        doc["policies"][0]["maxUnavailable"] = 0
        patch = {"data": {"policies.yaml": json.dumps(doc)}}
        self.kubectl("-n", NAMESPACE, "patch", "configmap", "centerpivot-config", "--type=merge", "-p", json.dumps(patch))

    def drain_budget(self, *, block: bool) -> None:
        spec = {"minAvailable": None, "maxUnavailable": 0} if block else {"maxUnavailable": None, "minAvailable": 1}
        self.kubectl("-n", WORKLOAD_NAMESPACE, "patch", "pdb", WORKLOAD, "--type=merge", "-p", json.dumps({"spec": spec}))

    def clear_hold(self, name: str, confirm: Callable[[str], None] | None = None) -> None:
        machine = self.kubectl_json("get", "machine", name)
        state = state_of(machine)
        if state.get("phase") != "Held":
            raise StepError(f"{name} has no readable Held state (phase: {state.get('phase')})")
        if any(state.get(key) is not None for key in ("grant", "confirm", "endGrant")) or state.get("workloads"):
            raise StepError(f"wait for {name}'s outstanding grant or workload recovery before clearing its hold")
        if confirm:
            scope = f"app {state['heldApp']} across policies" if state.get("heldApp") else "this node only"
            confirm(f"Remove the hold on {name} ({scope}): {state.get('reason')}. Updates may resume.")
        # Don't erase a different state if the Machine changes during the prompt. A status
        # heartbeat alone doesn't invalidate what the user confirmed.
        meta = machine["metadata"]
        path = "/metadata/annotations/" + STATE_ANNOTATION.replace("/", "~1")
        patch = [{"op": "test", "path": "/metadata/uid", "value": meta["uid"]},
                 {"op": "test", "path": path, "value": meta["annotations"][STATE_ANNOTATION]},
                 {"op": "remove", "path": path}]
        self.kubectl("patch", "machine", name, "--type=json", "-p", json.dumps(patch))

    def activate(self, spec: dict[str, Any]) -> None:
        if self.operator:
            self.policy(spec)
        else:
            self.install_policy(spec, operations=True)

    def wait_for_source(self, server: str, app_id: str, timeout: float = 120) -> None:
        """Wait for the operator to let update requests name server and app_id."""
        def allowed() -> bool:
            return allows_source(self.kubectl_json("get", "validatingadmissionpolicy", "centerpivot-node-restriction",
                                                   "--ignore-not-found"), server, app_id)

        if not poll(timeout, allowed, 2):
            raise StepError(f"the operator didn't allow update requests for app {app_id} within {int(timeout)}s")

    def condition(self, kind: str) -> dict[str, Any]:
        """Site e2e's status condition of type kind, or {} without one."""
        return cluster.condition(self.kubectl_json("get", "site", SITE, "--ignore-not-found"), kind)

    # The VMs' configuration, and rebuilds

    def kubectl_unbounded(self, *args: str) -> str:
        return must([str(BUILD / "bin" / "kubectl-unbounded"), *args], env={**os.environ, "KUBECONFIG": str(KUBECONFIG)},
                    timeout=120)

    def configure_machines(self) -> None:
        """Give the VMs' labels a MachineConfiguration, as the design asks. Its first version has the
        labels they joined with, so assigning it repaves nothing; it's locked, so later versions are
        new ones. The managed label then leaves the Machines' own nodeLabels, so a Machine whose Node
        is gone counts as managed only through its configuration."""
        labels: dict[str, str] | None = None
        for vm in self.vms:
            machine: dict[str, Any] = {}

            def registered() -> bool:
                nonlocal machine
                machine = self.kubectl_json("get", "machine", vm.name, "--ignore-not-found") or {}
                return bool(machine)

            if not poll(120, registered, 5):
                raise StepError(f"the host agent didn't register Machine {vm.name}")
            joined = ((machine.get("spec") or {}).get("kubernetes") or {}).get("nodeLabels") or {}
            if joined.get(MANAGED_LABEL) != "true":
                raise StepError(f"Machine {vm.name} didn't join with {MANAGED_LABEL}=true: {joined}")
            if labels is not None and joined != labels:
                raise StepError(f"the VMs joined with different labels: {labels} and {joined}")
            labels = joined
        assert labels is not None
        self.apply(machine_configuration(labels))
        number = self.configuration_version(labels)
        self.kubectl("patch", "machineconfigurationversion", f"{MACHINE_CONFIG}-v{number}", "--subresource=status",
                     "--type=merge", "-p", json.dumps({"status": {"deployed": True, "deployedMachines": len(self.vms)}}))
        managed = "/spec/kubernetes/nodeLabels/" + MANAGED_LABEL.replace("~", "~0").replace("/", "~1")
        for vm in self.vms:
            self.assign_configuration(vm, number)
            self.kubectl("patch", "machine", vm.name, "--type=json", "-p", json.dumps([{"op": "remove", "path": managed}]))
        self.record["configuration"] = {"version": number, "nodeLabels": labels}
        self.save()
        log(f"the VMs' labels come from MachineConfiguration {MACHINE_CONFIG}, version {number}")

    def configuration_version(self, node_labels: dict[str, str]) -> int:
        """The number of the MachineConfigurationVersion machina made with node_labels."""
        number = 0

        def made() -> bool:
            nonlocal number
            number = configuration_version(self.kubectl_json(
                "get", "machineconfigurationversions", "-l", f"unbounded-cloud.io/machine-configuration={MACHINE_CONFIG}"),
                node_labels)
            return number > 0

        if not poll(120, made, 5):
            raise StepError(f"machina made no MachineConfigurationVersion of {MACHINE_CONFIG} with {node_labels}")
        return number

    def assign_configuration(self, vm: VM, number: int) -> None:
        self.kubectl_unbounded("machine", "config", "assign", vm.name, "--config", MACHINE_CONFIG,
                               "--version", str(number))

    def publish_rebuild(self) -> int:
        """A version of the VMs' configuration that differs from the first only in a label, so a node
        assigned it repaves into a new machine and nothing else changes."""
        labels = {**self.record["configuration"]["nodeLabels"], CONFIG_VERSION_LABEL: "rebuilt"}
        self.apply(machine_configuration(labels))
        return self.configuration_version(labels)

    def rebuild(self, vm: VM, number: int) -> str:
        """Assign vm the configuration version number and delete its Node, which repaves its machine,
        and return the deleted Node's UID."""
        node = self.cluster.node(vm.name)
        if node is None:
            raise StepError(f"there's no Node {vm.name} to rebuild")
        record = self.record["nodes"][vm.name]
        if not record["uid"] or node["metadata"]["uid"] != record["uid"]:
            raise StepError(f"refusing to rebuild {vm.name} with an unrecognized UID")
        self.assign_configuration(vm, number)
        with self._record_lock:
            record["rebuilding"] = {"uid": record["uid"]}
            self.save()
        try:
            self.kubectl("delete", "node", vm.name)
        except (StepError, OSError):
            # A timeout is ambiguous. Retire the intent if the old Node is still there;
            # otherwise the next reset can finish an accepted delete.
            with contextlib.suppress(StepError, OSError):
                self.node_for_reset(vm)
            raise
        log(f"deleted Node {vm.name}, which rebuilds it")
        return node["metadata"]["uid"]

    # Joining

    def join(self, vm: VM) -> None:
        """Join the VM as Unbounded's ACL path does, but over SSH: the Ignition config
        kubectl-unbounded renders, with the agent's config, binary, and bootstrap unit."""
        binary = BUILD / "bin" / "unbounded-agent"
        digest = hashlib.sha256(binary.read_bytes()).hexdigest()
        env = {**os.environ, "KUBECONFIG": str(KUBECONFIG)}
        doc = json.loads(must([str(BUILD / "bin" / "kubectl-unbounded"), "machine", "manual-bootstrap", vm.name,
                               "--site", SITE, "--variant", "ignition", "--agent-url", AGENT_URL,
                               "--agent-sha256", digest, "--node-label", f"{MANAGED_LABEL}=true",
                               *(["--node-label", POLICY_SELECTOR] if not self.operator else []),
                               "--node-ip", vm.address], env=env, timeout=120))
        local = self.kubectl("config", "view", "--minify", "--raw", "-o",
                             "jsonpath={.clusters[0].cluster.server}").stdout.strip()
        payload = ignition_payload(doc, local, self.api_server)
        vm.copy(binary, payload["binary"])
        vm.ssh(f"sudo chmod 0755 {shlex.quote(payload['binary'])}")
        vm.ssh(f"sudo install -D -m {payload['config_mode']:o} /dev/stdin {shlex.quote(payload['config_path'])}",
               input=payload["config"])
        vm.ssh(f"sudo install -m 0644 /dev/stdin /etc/systemd/system/{payload['unit']} && sudo systemctl daemon-reload && "
               f"sudo systemctl enable --now --no-block {payload['unit']}", input=payload["unit_contents"])
        log(f"{vm.name}: started {payload['unit']}")

        def finished() -> bool:
            shown = vm.ssh(f"systemctl show {payload['unit']} -p ActiveState -p Result", check=False).stdout
            return "ActiveState=active" in shown or "ActiveState=failed" in shown

        done = poll(1500, finished, 10)
        shown = vm.ssh(f"systemctl show {payload['unit']} -p ActiveState -p Result", check=False).stdout
        if not done or "ActiveState=active" not in shown:
            journal = vm.ssh(f"sudo journalctl -u {payload['unit']} --no-pager -n 60", check=False).stdout
            raise StepError(f"{vm.name}: {payload['unit']} didn't finish: {shown.split()}\n{journal}")
        self.cluster.wait_ready(vm.name, 600)

    def check_joined(self, vm: VM, base_version: str) -> None:
        """What the host agent and node-info have to have done for centerpivot to update the node."""
        shown = vm.ssh(f"systemctl show {TRIDENT_AGENT} -p ActiveState -p DropInPaths", check=False).stdout
        if HOST_AGENT_DROP_IN not in shown or "ActiveState=active" not in shown:
            raise StepError(f"{vm.name}: the host agent didn't configure and start {TRIDENT_AGENT}: {shown.split()}")

        def watching() -> bool:
            journal = vm.ssh(f"sudo journalctl -b -u {TRIDENT_AGENT} -o cat --no-pager", check=False).stdout
            return "received node update" in journal.rsplit("agent process started", 1)[-1]

        if not poll(120, watching, 5):
            journal = vm.ssh(f"sudo journalctl -b -u {TRIDENT_AGENT} -o cat --no-pager -n 8", check=False).stdout
            raise StepError(f"{vm.name}: {TRIDENT_AGENT} isn't watching its Node:\n{journal}")
        machine = self.kubectl_json("get", "machine", vm.name)
        if machine is None:
            raise StepError(f"there's no Machine {vm.name}")

        def published() -> bool:
            return node_view(self.cluster.node(vm.name), machine)["version"] == base_version

        if not poll(300, published, 5):
            raise StepError(f"{vm.name}'s agent-info doesn't show {base_version}: "
                            f"{node_view(self.cluster.node(vm.name), machine)}")
        log(f"{vm.name}: trident-acl-agent watches its Node with the host agent's drop-in, and agent-info shows {base_version}")

    # Diagnostics

    def collect(self, directory: Path, *, vms: bool = True) -> None:
        log(f"collecting diagnostics in {directory}")
        extra = {
            "sites.yaml": ["get", "sites", "-o", "yaml"],
            "centerpivot.log": ["-n", NAMESPACE, "logs", "-l", "app.kubernetes.io/name=centerpivot", "--prefix",
                                "--tail=2000"],
            "node-info.log": ["-n", NAMESPACE, "logs", "-l", "app.kubernetes.io/name=centerpivot-node-info",
                              "--prefix", "--tail=200"],
            "workload.yaml": ["-n", WORKLOAD_NAMESPACE, "get", "deployments,pods,pdb", "-o", "yaml"],
        }
        if self.operator:
            extra["unbounded-operator.log"] = ["-n", NAMESPACE, "logs", "deployment/unbounded-operator", "--tail=2000"]
        self.cluster.diagnostics(directory / "cluster", extra)
        if self.nebraska.running():
            (directory / "nebraska.log").write_text(self.nebraska.logs())
        if vms:
            for vm in self.vms:
                try:
                    vm.diagnostics(directory / vm.name)
                except (StepError, OSError) as error:
                    log(f"warning: no diagnostics from {vm.name}: {error}")


# ---------------------------------------------------------------------------------------------
# Commands: up and down


def helm() -> str:
    """A Helm that runs: the one `make install-helm` puts in bin/, or one on PATH, or else the
    version the Makefile pins, downloaded into bin/ and checked, as `make install-helm` does."""
    local = REPO / "bin" / "helm"
    for candidate in (str(local), shutil.which("helm")):
        if candidate and Path(candidate).is_file() and host_run([candidate, "version", "--short"]).returncode == 0:
            return candidate
    version, sha = helm_pin((REPO / "Makefile").read_text())
    archive = f"helm-v{version}-linux-amd64.tar.gz"
    log(f"downloading Helm {version} into {local}")
    with urllib.request.urlopen(f"https://get.helm.sh/{archive}", timeout=120) as response:
        data = response.read()
    if hashlib.sha256(data).hexdigest() != sha:
        raise StepError(f"{archive} doesn't match the Makefile's checksum")
    with tarfile.open(fileobj=io.BytesIO(data)) as tar:
        member = tar.extractfile("linux-amd64/helm")
        if member is None:
            raise StepError(f"{archive} has no linux-amd64/helm")
        local.parent.mkdir(parents=True, exist_ok=True)
        local.write_bytes(member.read())
    local.chmod(0o755)
    return str(local)


def check_prerequisites() -> None:
    missing = [tool for tool in ("podman", "kind", "kubectl", "go", "qemu-system-x86_64", "openssl", "ssh")
               if not shutil.which(tool)]
    if missing:
        die(f"the e2e needs {', '.join(missing)}")
    if host_run(["sudo", "-n", "true"]).returncode != 0:
        die("the e2e needs sudo without a password prompt, for kind on root Podman and its bridge")
    unset = [name for name in ("ACL_AB_REGISTRY", "ACL_AB_ISO_REPO", "ACL_AB_COSI_REPO", "ACL_AB_BASE_TAG",
                               "ACL_AB_UPDATE_TAG") if not os.environ.get(name)]
    if unset:
        die(f"set {', '.join(unset)}; README.md explains them")


def front_running() -> bool:
    """Whether a demo's serve is running on the environment: while it runs, it holds a lock on the
    record it writes."""
    try:
        record = (BUILD / FRONT_RECORD).open()
    except FileNotFoundError:
        return False
    with record:
        try:
            fcntl.flock(record, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
    return False


@contextlib.contextmanager
def exclusive() -> Iterator[None]:
    """Hold the environment for up, down, one scenario run, or one demo action, at a time. A demo's
    serve holds it while it starts, so none starts while it's held."""
    try:
        directory = os.open(STATE, os.O_RDONLY | os.O_DIRECTORY)
    except FileNotFoundError as error:
        raise StepError(f"there's no environment in {STATE}; run `up`") from error
    try:
        try:
            fcntl.flock(directory, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise StepError("a scenario run, a demo action, or down is using the environment; wait for it to finish") from error
        yield
    finally:
        os.close(directory)


def refuse_while_serving() -> None:
    if front_running():
        raise StepError("a demo's serve is running on this environment; stop it first")


def unclaimed(state: Path) -> str:
    """Why up can't make an environment in state: it has one already, or holds files up didn't make.
    "" if it can: state is new, or holds only the artifacts of earlier runs."""
    if (state / STATE_FILE.name).exists():
        return f"{state} has an environment already; `down` it first"
    others = sorted(path.name for path in state.iterdir() if path.name != RUNS.name) if state.is_dir() else []
    if others:
        return (f"{state} holds {', '.join(others[:5])}, which up didn't make; set CP_E2E_STATE_DIR to a new or "
                "empty directory")
    return ""


def made_by_up(state: Path, vms: int) -> list[Path]:
    """What up makes in state, which down removes, the record last. The runs' artifacts stay."""
    return [state / KUBECONFIG.name, state / BUILD.name, state / TLS_DIR.name, state / "cluster",
            *(state / f"vm{number}" for number in range(1, vms + 1)), state / STATE_FILE.name]


def cmd_up(args: argparse.Namespace) -> None:
    check_prerequisites()
    STATE.mkdir(parents=True, exist_ok=True)
    # Held until the snapshots are saved, so down doesn't remove what up is still making.
    with exclusive():
        problem = unclaimed(STATE)
        if problem:
            die(problem)
        spec = cluster.ClusterSpec(user=getpass.getuser(), node_image=KIND_NODE_IMAGE)
        external = getattr(args, "external_trident", False)
        install = INSTALL_DIRECT if external or getattr(args, "direct", False) else INSTALL_OPERATOR
        # Written first, so down can remove what a failed up made.
        e2e = E2E(spec, {"cluster": spec.to_dict(), "created": datetime.datetime.now().isoformat(timespec="seconds"),
                         "install": install, "externalTrident": external})
        e2e.save()
        try:
            up(e2e)
        except StepError as error:
            log(f"up failed: {error}")
            e2e.collect(RUNS / f"{stamp()}-up")
            die("`down` removes what up made", 1)
    log(f"up: {', '.join(vm.name for vm in e2e.vms)} joined, at snapshot {SNAPSHOT}, centerpivot installed "
        f"{'through the operator' if e2e.operator else 'from its manifests'}; try `run`")


def up(e2e: E2E) -> None:
    e2e.build()
    e2e.record["update"] = e2e.images()
    e2e.save()
    e2e.cluster.create()
    e2e.cluster.load_image(MACHINA_IMAGE)
    e2e.cluster.load_image(CENTERPIVOT_IMAGE)
    if e2e.operator:
        e2e.cluster.load_image(OPERATOR_IMAGE)
    if not e2e.operator:
        e2e.check_machine_only()
    e2e.install_control_plane()
    tls = serve.make_tls(TLS_DIR, [f"IP:{e2e.spec.gateway}"], run=host_run, log=log)
    ca = tls.ca_cert.read_text()
    base_version = e2e.record["update"]["baseVersion"]
    # One at a time: the first may install the base into the shared cache.
    for vm in e2e.vms:
        vm.abupdate("up", "--nic-tap", e2e.spec.taps[vm.number - 1], "--nic-address", vm.address,
                    "--hostname", vm.name, "--ssh-port", str(vm.ssh_port), "--memory", str(VM_MEMORY),
                    timeout=7200, stream=True)
        if vm.version() != base_version:
            raise StepError(f"{vm.name} runs {vm.version()}, not the base's {base_version}")
        vm.trust(ca)
        if e2e.trident_prefix == EXTERNAL_PREFIX:
            # The host chooses the prefix before enrollment. The normal worker startup still
            # provides kubelet credentials, but its drop-in sorts before the host's setting.
            vm.ssh(f"sudo install -D -m 0644 /dev/stdin {EXTERNAL_DROP_IN}", input=EXTERNAL_CONFIG)
    parallel(e2e.join, e2e.vms)
    e2e.configure_machines()
    e2e.install_centerpivot(ca)
    for vm in e2e.vms:
        e2e.check_joined(vm, base_version)
    e2e.record["nodes"] = {vm.name: e2e.cluster.record(vm.name, PREFIX) for vm in e2e.vms}
    e2e.save()
    parallel(lambda vm: vm.abupdate("snapshot", "save", SNAPSHOT, "--force", timeout=1800), e2e.vms)


def cmd_down(_: argparse.Namespace) -> None:
    if not STATE.is_dir():
        log(f"there's no environment in {STATE}; nothing removed")
        return
    with exclusive():
        refuse_while_serving()
        remove_environment()


def remove_environment() -> None:
    """Remove what up made, but the runs' artifacts. The caller holds the environment."""
    # up records the environment first, so without the record there's nothing of up's to remove, and the
    # directory may well be someone else's.
    if not STATE_FILE.is_file():
        log(f"there's no environment in {STATE}; nothing removed")
        return
    spec = cluster.ClusterSpec.from_dict(json.loads(STATE_FILE.read_text())["cluster"])
    e2e = E2E(spec, {})
    # Only a VM that didn't stop needs its state kept for another down.
    vm_failures: list[str] = []
    for vm in e2e.vms:
        if vm.state_dir.is_dir():
            try:
                vm.abupdate("down", timeout=300)
            except (StepError, OSError) as error:
                vm_failures.append(str(error))
    try:
        e2e.nebraska.stop()
    except (StepError, OSError) as error:
        log(f"warning: stopping Nebraska: {error}")
    for failure in e2e.cluster.delete():
        log(f"warning: {failure}")
    if vm_failures:
        raise StepError("couldn't stop every VM; run down again:\n" + "\n".join(vm_failures))
    for path in made_by_up(STATE, spec.vms):
        if path.is_dir() and not path.is_symlink():
            shutil.rmtree(path)
        elif path.exists() or path.is_symlink():
            path.unlink()
    log(f"removed the environment; the runs' artifacts are in {RUNS}" if RUNS.is_dir() else "removed the environment")


def cmd_status(_: argparse.Namespace) -> None:
    e2e = E2E.load()
    update = e2e.record.get("update", {})
    print(f"Update    {update.get('tag', '-')}, {update.get('baseVersion', '?')} to {update.get('version', '?')}")
    print(f"Install   {'through the operator' if e2e.operator else 'from the manifests (--direct)'}")
    print(f"Nebraska  {'running at ' + e2e.nebraska.url if e2e.nebraska.running() else 'stopped'}")
    if not e2e.cluster.exists():
        print("Cluster   missing")
        return
    machines = e2e.kubectl_json("get", "machines")
    nodes = e2e.kubectl_json("get", "nodes")
    sample = sample_of([vm.name for vm in e2e.vms], nodes, machines, None)
    for vm in e2e.vms:
        view = sample["nodes"][vm.name]
        print(f"{vm.name}  {'Ready' if view['ready'] else 'NotReady'}, {view['version'] or '?'}, {view['phase']}"
              f"{', tainted' if view['tainted'] else ''}{': ' + view['reason'] if view['reason'] else ''}; "
              f"ssh -p {vm.ssh_port} -i {vm.state_dir / 'ssh' / 'id_ed25519'} core@127.0.0.1")


# ---------------------------------------------------------------------------------------------
# Scenarios


class Monitor:
    """Samples the nodes' phases, and the workload's availability, every SAMPLE_SECONDS, in a
    thread, for the scenario's checks and its timeline."""

    def __init__(self, e2e: E2E) -> None:
        self.e2e = e2e
        self.names = [vm.name for vm in e2e.vms]
        self.samples: list[dict[str, Any]] = []
        self.errors = 0
        self._last_start = time.monotonic()
        self._largest_gap = 0.0
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._thread = threading.Thread(target=self._loop, name="monitor", daemon=True)

    def __enter__(self) -> Monitor:
        self.sample()
        self._thread.start()
        return self

    def __exit__(self, *exc_info: object) -> None:
        self._stop.set()
        self._thread.join(timeout=60)
        if exc_info[0] is None:
            with self._lock:
                self._check_gap()

    def _check_gap(self) -> None:
        # A slow or failed read can also leave the tail of the timeline unobserved.
        gap = max(self._largest_gap, time.monotonic() - self._last_start)
        if gap > MAX_SAMPLE_GAP:
            raise StepError(f"observation gap of {gap:.1f}s exceeds {MAX_SAMPLE_GAP}s "
                            f"({self.errors} failed samples)")

    def _loop(self) -> None:
        while not self._stop.wait(SAMPLE_SECONDS):
            try:
                self.sample()
            except (StepError, json.JSONDecodeError, KeyError) as error:
                self.errors += 1
                log(f"warning: couldn't sample the cluster: {error}")

    def sample(self) -> dict[str, Any]:
        started = time.monotonic()
        deployment = self.e2e.kubectl("-n", WORKLOAD_NAMESPACE, "get", "deployment", WORKLOAD, "-o", "json",
                                      "--ignore-not-found").stdout
        # Read durable decisions before their Node effects. A retry can start
        # draining between the two reads while protections span both attempts.
        machines = self.e2e.kubectl_json("get", "machines")
        sample = sample_of(self.names, self.e2e.kubectl_json("get", "nodes"), machines,
                           json.loads(deployment) if deployment.strip() else None,
                           self.e2e.kubectl_json("get", "machineoperations"), self.e2e.trident_prefix)
        with self._lock:
            # The first read in one sample and the last in the next bound the blind interval.
            self._largest_gap = max(self._largest_gap, time.monotonic() - self._last_start)
            self._last_start = started
            sample["started"] = started
            previous = self.samples[-1] if self.samples else None
            self.samples.append(sample)
        for name, view in sample["nodes"].items():
            before = previous["nodes"][name] if previous else None
            if before is None or (before["phase"], before["reason"]) != (view["phase"], view["reason"]):
                log(f"{name}: {view['phase']}{', tainted' if view['tainted'] else ''}"
                    f"{': ' + view['reason'] if view['reason'] else ''}")
        return sample

    def latest(self) -> dict[str, Any]:
        with self._lock:
            if not self._stop.is_set():
                self._check_gap()
            return self.samples[-1]

    def all(self) -> list[dict[str, Any]]:
        with self._lock:
            return list(self.samples)


class Context:
    """One scenario's run: its Nebraska app, its checks, and its artifacts."""

    def __init__(self, e2e: E2E, front: serve.Front, name: str, directory: Path, *,
                 step: Callable[[str], None] = lambda _: None, confirm: Callable[[str], None] | None = None) -> None:
        self.e2e = e2e
        self.front = front
        self.step = step
        self.confirm = confirm
        self.name = name
        self.directory = directory
        self.update = e2e.record["update"]
        self.target = self.update["version"]
        self.base = self.update["baseVersion"]
        self.results: list[dict[str, Any]] = []
        self.app: nebraska.App | None = None
        self.monitor: Monitor | None = None
        # The front's Omaha log is the whole run's; the scenario's starts here.
        self.omaha_start = len(front.omaha)
        self.a, self.b = e2e.vms[0], e2e.vms[1]
        # Events from earlier scenarios outlive them.
        self.started = datetime.datetime.now(datetime.timezone.utc)

    # Checks

    def expect(self, ok: bool, check: str, detail: str = "") -> bool:
        self.results.append({"scenario": self.name, "check": check, "ok": bool(ok), "detail": "" if ok else detail})
        log(f"{'ok' if ok else 'FAIL'}: {self.name}: {check}{'' if ok or not detail else ': ' + detail}")
        return bool(ok)

    def failed(self) -> bool:
        return any(not result["ok"] for result in self.results)

    # Setting up

    def reset(self) -> None:
        """Return the VMs and the cluster to the joined snapshot, with centerpivot paused, or, when
        up installed it straight from its manifests, off. Turning it off through the operator would
        uninstall it."""
        e2e = self.e2e
        e2e.activate(e2e.paused_policy())
        e2e.kubectl("delete", "namespace", WORKLOAD_NAMESPACE, "--ignore-not-found", "--wait=false")
        e2e.kubectl("delete", "machineoperations", "-l", f"{E2E_LABEL}=true", "--ignore-not-found")
        # A rebuild leaves its node assigned a later version of the configuration, which the
        # snapshot's node doesn't run.
        configuration = e2e.record.get("configuration")
        if configuration:
            for vm in e2e.vms:
                e2e.assign_configuration(vm, configuration["version"])
        parallel(lambda vm: vm.abupdate("snapshot", "restore", SNAPSHOT, "--hold", timeout=1800), e2e.vms)
        # The nodes joined without the autoscalers' annotations. One a held node kept would stay
        # without its marker, which the reset removes with centerpivot's other annotations.
        annotations = {key: None for key in ALL_PROTECTIONS}
        if e2e.trident_prefix == EXTERNAL_PREFIX:
            annotations.update({f"{EXTERNAL_PREFIX}/{key}": None for key in PROTOCOL_KEYS})
        labels = json.dumps({"metadata": {"labels": {**joined_labels(e2e.record), CONFIG_VERSION_LABEL: None},
                                          "annotations": annotations}})
        for vm in e2e.vms:
            if e2e.node_for_reset(vm, restoring=True) is not None:
                e2e.cluster.reset_to(vm.name, e2e.record["nodes"][vm.name], PREFIX)
                e2e.kubectl("patch", "node", vm.name, "--type=merge", "-p", labels)
            e2e.kubectl("annotate", "machine", vm.name, f"{STATE_ANNOTATION}-")
        e2e.kubectl("-n", WORKLOAD_NAMESPACE, "delete", "pods", "--all", "--grace-period=0", "--force",
                    "--ignore-not-found", check=False)
        parallel(lambda vm: vm.abupdate("resume", "--restart", TRIDENT_AGENT, timeout=600), e2e.vms)
        for vm in e2e.vms:
            e2e.ensure_node(vm)
            e2e.cluster.wait_ready(vm.name, 300)
        if not poll(300, lambda: e2e.kubectl("get", "namespace", WORKLOAD_NAMESPACE, "--ignore-not-found").stdout == ""):
            raise StepError(f"namespace {WORKLOAD_NAMESPACE} is still there")

    def label(self, vm: VM, label: str) -> None:
        self.e2e.kubectl("label", "node", vm.name, "--overwrite", f"{label}=true")

    def deploy_workload(self, replicas: int = 2) -> None:
        self.e2e.apply(*workload_manifests(replicas))
        self.e2e.kubectl("-n", WORKLOAD_NAMESPACE, "rollout", "status", f"deployment/{WORKLOAD}", "--timeout=300s")
        if replicas == len(self.e2e.vms):
            pods = self.e2e.kubectl_json("-n", WORKLOAD_NAMESPACE, "get", "pods", "-l", f"app.kubernetes.io/name={WORKLOAD}")
            hosts = sorted(p["spec"].get("nodeName", "") for p in pods["items"] if not p["metadata"].get("deletionTimestamp"))
            if hosts != sorted(vm.name for vm in self.e2e.vms):
                raise StepError(f"expected one workload replica on each worker before the rollout, found {hosts}")

    def enable(self, *, observe_rebuild: bool = False, **settings: Any) -> None:
        """A Nebraska app of the scenario's own, which offers the update, and centerpivot on for it."""
        self.app = self.e2e.nebraska.create_app(
            name=self.name, track=TRACK, version=self.target, base_url=self.front.image_url(""),
            filename=self.update["filename"], size=self.update["size"], sha384=self.update["sha384"],
            update_timeout_minutes=GROUP_UPDATE_TIMEOUT_MINUTES)
        values = {**SETTINGS, **settings}
        problem = budget_problem(values)
        if problem:
            raise StepError(problem)
        spec = center_pivot(self.front.update_url, self.app.id, values)
        if observe_rebuild:
            # The scheduler labels its node count with the policy's app name, not the Nebraska ID.
            spec["apps"][0]["name"] = f"{APP_NAME}-{self.app.id}"
        self.e2e.activate(spec)
        if observe_rebuild:
            self.check_missing_slot(time.monotonic())
        elif self.e2e.operator:
            # The operator renders the policy's app into the node admission policy, which otherwise
            # refuses the first update request.
            self.e2e.wait_for_source(self.front.update_url, self.app.id)
        log(f"centerpivot is on for app {self.app.id}")

    # Waiting

    def wait(self, what: str, done: Callable[[dict[str, Any]], bool], timeout: float = UPDATE_SECONDS) -> dict[str, Any]:
        assert self.monitor is not None
        deadline = time.monotonic() + timeout
        while True:
            sample = self.monitor.latest()
            if done(sample):
                return sample
            if time.monotonic() >= deadline:
                raise StepError(f"timed out after {int(timeout)}s waiting for {what}; the nodes: "
                                f"{json.dumps({name: {k: v[k] for k in ('phase', 'reason', 'version')} for name, v in sample['nodes'].items()})}")
            time.sleep(SAMPLE_SECONDS)

    def updated(self, vm: VM) -> Callable[[dict[str, Any]], bool]:
        return lambda sample: updated(sample["nodes"][vm.name], self.target)

    def phase(self, vm: VM, *phases: str) -> Callable[[dict[str, Any]], bool]:
        return lambda sample: sample["nodes"][vm.name]["phase"] in phases

    # Checking

    def check_missing_slot(self, enabled: float) -> None:
        """Wait for the other node to return, requiring a fresh blocked pass while it's gone."""
        assert self.monitor is not None and self.app is not None
        app_name = f"{APP_NAME}-{self.app.id}"
        blocked = False
        admission: concurrent.futures.Future[None] | None = None

        def returned(sample: dict[str, Any]) -> bool:
            nonlocal blocked
            if admission is not None and admission.done():
                admission.result()
            if sample["started"] < enabled:
                return False
            a, b = sample["nodes"][self.a.name], sample["nodes"][self.b.name]
            due = (a["managed"] and a["canary"] and not a["paused"] and not unavailable(a) and a["phase"] == "Idle"
                   and not a["lastCheck"] and not a["endGrant"] and a["machineId"] and a["version"] == self.base)
            if not blocked and not b["exists"] and due:
                # Bracket the scrape with absence checks. Only the canary can be due.
                blocked = (any(blocked_canary(text, app_name, self.base) for text in self.e2e.metrics())
                           and self.e2e.cluster.node(self.b.name) is None)
            return b["ready"]

        # The scheduler can see the enabled Site and the Node can return before the
        # operator updates admission. Observe while the bounded source wait runs.
        with concurrent.futures.ThreadPoolExecutor(1) as pool:
            if self.e2e.operator:
                admission = pool.submit(self.e2e.wait_for_source, self.front.update_url, self.app.id)
            self.wait(f"{self.b.name} to be rebuilt", returned, REBUILD_SECONDS)
            if admission is not None:
                admission.result()
        gone = [s for s in self.monitor.all() if s["started"] >= enabled and not s["nodes"][self.b.name]["exists"]]
        self.expect(blocked and not any(s["nodes"][self.a.name]["phase"] in UPDATING_PHASES for s in gone),
                    f"the scheduler blocked {self.a.name} while {self.b.name}'s Machine had no Node",
                    f"{len(gone)} enabled samples without the Node; {self.a.name}'s phases {phases_seen(gone, self.a.name)}; "
                    f"unavailable for {app_name}: {blocked}")

    def check_rollout(self, samples: list[dict[str, Any]], drained: list[VM]) -> None:
        """Check the one-slot rollout and its workload, including failed attempts."""
        updating = most_updating(samples)
        self.expect(updating == 1, "one node updated at a time", f"up to {updating} updated at once")
        over = [s["time"] for s in samples if sum(unavailable(v) for v in s["nodes"].values()) > SETTINGS["maxUnavailable"]]
        self.expect(not over, "at most one node was unavailable at a time", f"both unavailable at {over[:5]}")
        outages = [(s["time"], s["available"]) for s in samples if (s["available"] or 0) < 1]
        self.expect(not outages, "the workload stayed available",
                    f"available replicas (None means missing Deployment): {outages[:5]}")
        for vm in drained:
            problems = drain_problems(samples, vm.name)
            self.expect(not problems, f"{vm.name} kept both autoscaler protections through drain, holds, and recovery",
                        "; ".join(problems[:3]))
            # The pass that makes the node Idle writes its Node after its state.
            cleared = poll(60, lambda name=vm.name: unprotected(self.e2e.cluster.node(name)))
            self.expect(cleared, f"{vm.name} carries neither protection once it updated",
                        "the Node is missing or still has an autoscaler annotation or marker")

    def instances(self) -> dict[str, dict[str, Any]]:
        """Nebraska's instances of the app, by ID, with their status histories, oldest first."""
        assert self.app is not None
        found = {}
        for instance in self.e2e.nebraska.instances(self.app):
            history = self.e2e.nebraska.status_history(self.app, instance["id"])
            found[instance["id"]] = {**(instance.get("application") or {}),
                                     "history": [entry.get("status") for entry in reversed(history)]}
        return found

    def check_updated(self, vm: VM) -> None:
        view = self.monitor.latest()["nodes"][vm.name] if self.monitor else {}
        self.expect(vm.version() == self.target, f"{vm.name} booted {self.target}", f"it runs {vm.version()}")
        self.expect(view.get("version") == self.target, f"{vm.name}'s agent-info shows {self.target}", str(view))
        # Its next check, a check interval after the update, records the check before sending it.
        self.expect(not view.get("tainted") and not view.get("endGrant")
                    and (not view.get("grant") or view.get("phase") == "Checking"),
                    f"{vm.name} has no taint and no grant left", str(view))
        instance = self.instances().get(view.get("machineId", ""), {})
        self.expect(instance.get("status") == nebraska.STATUS_COMPLETE and instance.get("version") == self.target,
                    f"Nebraska has {vm.name}'s update Complete at {self.target}",
                    f"{nebraska.status_name(instance.get('status'))} at {instance.get('version')}")
        progress = [nebraska.STATUS_DOWNLOADING, nebraska.STATUS_DOWNLOADED, nebraska.STATUS_INSTALLED,
                    nebraska.STATUS_COMPLETE]
        history = [status for status in instance.get("history", []) if status in progress]
        self.expect(history[-len(progress):] == progress,
                    f"trident-acl-agent reported {vm.name}'s download, install, and completion to Nebraska",
                    str([nebraska.status_name(status) for status in instance.get("history", [])]))

    def check_grant_ended(self, vm: VM, what: str) -> None:
        """Nebraska recorded a failed update of vm: centerpivot ended a grant of vm's."""
        view = self.monitor.latest()["nodes"][vm.name] if self.monitor else {}
        history = self.instances().get(view.get("machineId", ""), {}).get("history", [])
        self.expect(nebraska.STATUS_ERROR in history, f"centerpivot ended {vm.name}'s grant {what}, which Nebraska "
                    "has as failed", str([nebraska.status_name(status) for status in history]))

    def check_agent_follows(self, vm: VM, before: str) -> None:
        """vm was rebuilt into a new machine, and the host agent pointed trident-acl-agent at its
        kubelet's certificate."""
        machine = vm.machine()
        self.expect(machine != before, f"{vm.name} was rebuilt into a new machine", f"it still runs {before}")
        drop_in = vm.ssh(f"sudo cat {HOST_AGENT_DROP_IN}", check=False).stdout
        self.expect(f"BindReadOnlyPaths=/var/lib/machines/{machine}/var/lib/kubelet/pki:" in drop_in,
                    f"{vm.name}'s trident-acl-agent reads the kubelet certificate in {machine}", drop_in)

    def check_not_updated(self, vm: VM) -> None:
        self.expect(vm.version() == self.base, f"{vm.name} still runs {self.base}", f"it runs {vm.version()}")

    def check_one_instance_each(self, vms: list[VM]) -> None:
        """The service's checks and the agent's are the same Nebraska instance for each node."""
        assert self.monitor is not None
        nodes = self.monitor.latest()["nodes"]
        ids = [nodes[vm.name]["machineId"] for vm in vms]
        found = set(self.instances())
        self.expect(all(ids) and len(found) == len(vms) and found == set(ids),
                    f"Nebraska has one distinct instance for each of {', '.join(vm.name for vm in vms)}, "
                    "the ID agent-info shows", f"it has {sorted(found)}, agent-info shows {ids}")

    def check_ready(self, status: str, reason: str, check: str, *, mentions: str = "", excludes: str = "",
                    timeout: float = 120) -> None:
        """Check Site e2e's CenterPivotReady condition, which the operator writes from the Machines'
        states, once it shows status and reason, and its message names mentions and not excludes.
        Without the operator, nothing writes it, so there's nothing to check."""
        if not self.e2e.operator:
            return
        condition: dict[str, Any] = {}

        def shown() -> bool:
            nonlocal condition
            condition = self.e2e.condition("CenterPivotReady")
            message = condition.get("message", "")
            return (condition.get("status") == status and condition.get("reason") == reason and mentions in message
                    and not (excludes and excludes in message))

        self.expect(poll(timeout, shown, 5), check,
                    json.dumps({key: condition.get(key) for key in ("status", "reason", "message")}))

    def write(self) -> None:
        self.directory.mkdir(parents=True, exist_ok=True)
        if self.monitor:
            (self.directory / "timeline.json").write_text(json.dumps(self.monitor.all(), indent=1) + "\n")
        (self.directory / "omaha.json").write_text(json.dumps(self.front.omaha[self.omaha_start:], indent=1) + "\n")
        if self.app:
            try:
                (self.directory / "nebraska.json").write_text(json.dumps(
                    {"app": dataclasses.asdict(self.app), "instances": self.instances()}, indent=1) + "\n")
            except StepError as error:
                log(f"warning: couldn't read Nebraska's instances: {error}")
        (self.directory / "results.json").write_text(json.dumps(self.results, indent=1) + "\n")


Scenario = Callable[[Context], None]
SCENARIOS: dict[str, tuple[str, Scenario]] = {}


def scenario(name: str, description: str) -> Callable[[Scenario], Scenario]:
    def register(func: Scenario) -> Scenario:
        SCENARIOS[name] = (description, func)
        return func
    return register


@scenario("rolling", "Both nodes update, one at a time, a workload with a PodDisruptionBudget stays available, and "
                     "an unfinished MachineOperation uses the policy's slot, but a held one doesn't")
def rolling(ctx: Context) -> None:
    ctx.step("Deploy two replicas with a budget that keeps one available. Give node 1 a suspended operation and "
             "node 2 an unfinished one. Only the unfinished operation should consume a slot.")
    ctx.deploy_workload()
    # A selector rollout holds the operations whose turn hasn't come, and nothing runs them, so one
    # doesn't keep its node from updating. One that's released and unfinished makes its node
    # unavailable, which uses the policy's one slot: nothing here runs HostPowerOn, which only a
    # provider's controller does.
    held, unfinished = "centerpivot-e2e-held", "centerpivot-e2e-unfinished"
    ctx.e2e.apply(machine_operation(held, ctx.a.name, "NodeReboot", suspend=True),
                  machine_operation(unfinished, ctx.b.name, "HostPowerOn"))
    # The metric counts since centerpivot started, so the scenario's are what it adds.
    counted = ctx.e2e.phase_counts()
    ctx.step("Enable a one-slot rollout. Both nodes are due, but the unavailable metric should rise first.")
    with Monitor(ctx.e2e) as ctx.monitor:
        ctx.enable()
        # Both nodes are due at once, so a free slot would be given within this.
        time.sleep(SCHEDULE_SECONDS)
        blocked = ctx.e2e.blocked()
        seen = {vm.name: phases_seen(ctx.monitor.all(), vm.name) for vm in (ctx.a, ctx.b)}
        ctx.expect(not any(set(phases) & UPDATING_PHASES for phases in seen.values()) and "unavailable" in blocked,
                   f"no node got a slot while {ctx.b.name}'s unfinished MachineOperation made it unavailable",
                   f"phases {seen}; updates blocked by {sorted(blocked)}")
        ctx.step("Delete the unfinished operation to release the slot. Watch stage and finalize requests alternate "
                 "with drains and restarts, one node at a time. At least one replica should stay available.")
        ctx.e2e.kubectl("delete", "machineoperation", unfinished)
        log(f"deleted {ctx.b.name}'s unfinished MachineOperation")
        ctx.wait(f"both nodes to update, though a held MachineOperation names {ctx.a.name}",
                 lambda s: ctx.updated(ctx.a)(s) and ctx.updated(ctx.b)(s), 2 * UPDATE_SECONDS)
    operation = ctx.e2e.kubectl_json("get", "machineoperation", held) or {}
    ctx.expect(not (operation.get("status") or {}).get("phase"), f"{ctx.a.name}'s held MachineOperation never ran",
               str(operation.get("status")))
    added = {step: count - counted.get(step, 0) for step, count in ctx.e2e.phase_counts().items()}
    ctx.expect(all(added.get(step) == 2 for step in UPDATE_PATH),
               "centerpivot_phase_seconds counted each phase of both updates",
               str({f"{a}->{b}": added.get((a, b), 0) for a, b in UPDATE_PATH}))
    samples = ctx.monitor.all()
    ctx.check_rollout(samples, [ctx.a, ctx.b])
    for vm in (ctx.a, ctx.b):
        ctx.check_updated(vm)
        # Finalizing can pass between two samples; its request stays on the Node through the restart.
        seen = phases_seen(samples, vm.name)
        operations = operations_seen(samples, vm.name)
        ctx.expect(all(phase in seen for phase in ("Staging", "Draining", "Restarting", "Recovering"))
                   and operations == {"stage", "finalize"},
                   f"{vm.name} staged, drained, finalized, restarted, and recovered",
                   f"phases {seen}, requests {sorted(operations)}")
        if ctx.e2e.trident_prefix == EXTERNAL_PREFIX:
            unexpected = {key for sample in samples for key in sample["nodes"][vm.name]["defaultProtocolKeys"]}
            ctx.expect(not unexpected, f"{vm.name} used only {EXTERNAL_PREFIX} for Trident", str(unexpected))
            config = vm.ssh(f"sudo cat {EXTERNAL_DROP_IN}").stdout
            ctx.expect(config == EXTERNAL_CONFIG, f"{vm.name} kept its host's Trident prefix across reboot", config)
            annotations = ctx.e2e.cluster.node(vm.name)["metadata"]["annotations"]
            ctx.expect(f"{EXTERNAL_PREFIX}/update-request" not in annotations and
                       all(f"{EXTERNAL_PREFIX}/{key}" in annotations for key in ("update-status", "update-commit-status")),
                       f"{vm.name} kept both Trident statuses and cleared the completed request", str(list(annotations)))
    ctx.check_one_instance_each([ctx.a, ctx.b])
    ctx.check_ready("True", "Reconciled", "CenterPivotReady is True, with no node held", excludes="held")
    if ctx.e2e.operator:
        ctx.step("Disable the last Site, verify ordered removal, then restore the same installation.")
        env = ctx.e2e
        env.stop_new_updates()
        before = env.kubectl_json("-n", NAMESPACE, "get", "configmap", "centerpivot-config")
        env.apply(site_manifest(env.spec, {"enabled": False}))
        if not poll(480, lambda: not env.kubectl("-n", NAMESPACE, "get", "configmap", "centerpivot",
                                                 "--ignore-not-found").stdout):
            raise StepError("installation remained after a settled shutdown")
        after = env.kubectl_json("-n", NAMESPACE, "get", "configmap", "centerpivot-config")
        ctx.expect(before["data"] == after["data"] and before["metadata"]["uid"] == after["metadata"]["uid"],
                   "shutdown preserved the administrator's rollout document", "")
        env.kubectl("get", "validatingadmissionpolicy/centerpivot-machine-state-protection",
                    "validatingadmissionpolicybinding/centerpivot-machine-state-protection")
        remaining = env.kubectl("-n", NAMESPACE, "get", "deployment/centerpivot", "daemonset/centerpivot-node-info",
                                "clusterrolebinding/centerpivot", "--ignore-not-found", "-o", "name").stdout
        ctx.expect(not remaining, "workloads and update rights were removed before the installation ConfigMap", remaining)
        env.apply(site_manifest(env.spec, {"enabled": True}))
        env.wait_for_workload("deployment", "centerpivot")
        env.wait_for_workload("daemonset", "centerpivot-node-info")
        ctx.check_ready("True", "Reconciled", "re-enabling restored the paused installation")


@scenario("status-repair", "A broken status cannot authorize a drain; the agent repairs it on the same request")
def status_repair(ctx: Context) -> None:
    ctx.step("Pause node 2, deploy a workload and stop node 1's agent before it sees the request.")
    ctx.label(ctx.b, PAUSED_LABEL)
    ctx.deploy_workload()
    ctx.a.stop_agent()
    ctx.step("Inject malformed JSON during stage. Restart the agent as soon as centerpivot diagnoses it.")
    with Monitor(ctx.e2e) as ctx.monitor:
        ctx.enable()
        name = ctx.a.name
        issued = ctx.wait("the original stage request", lambda s: caught_staging(name, s, ctx.target))
        request = issued["nodes"][name]["request"]
        key = f"{ctx.e2e.trident_prefix}/update-status"
        ctx.e2e.kubectl("annotate", "node", name, "--overwrite", key + "={")
        observed = ctx.wait("the invalid status diagnostic",
                            lambda s: "Invalid Trident status" in s["nodes"][name]["reason"], 90)
        before = observed["nodes"][name]
        ctx.expect(before["phase"] == "Staging" and not before["tainted"] and before["request"] == request,
                   "the invalid status left the host serving on the original request", str(before))
        ctx.a.start_agent()
        ctx.wait("the agent to repair status and complete the update", ctx.updated(ctx.a))
    ctx.step("Inspect the repaired update, its request IDs, and Nebraska's record.")
    samples = ctx.monitor.all()
    requests = {s["nodes"][name]["request"] for s in samples} - {""}
    ctx.expect(len(requests) == 2 and {update_id(r) for r in requests} == {update_id(request)}
               and operations_seen(samples, name) == {"stage", "finalize"},
               "one stage and one finalize completed the same update", str(len(requests)))
    ctx.check_rollout(samples, [ctx.a])
    ctx.check_updated(ctx.a)
    ctx.check_one_instance_each([ctx.a])


@scenario("silent-agent", "A node whose agent doesn't answer is held on its own, and the other node updates")
def silent_agent(ctx: Context) -> None:
    ctx.step("Mark node 1 as the canary and stop its Trident agent with a runtime mask. No one will answer stage.")
    ctx.label(ctx.a, CANARY_LABEL)
    # --runtime: gone at the next boot, and the next scenario restores the snapshot anyway.
    ctx.a.stop_agent()
    ctx.step("Enable centerpivot. Watch the canary's stage request time out and its Nebraska grant end.")
    with Monitor(ctx.e2e) as ctx.monitor:
        ctx.enable()
        ctx.wait(f"{ctx.a.name} to be held", ctx.phase(ctx.a, "Held"))
        ctx.step("Inspect the node-only hold: the canary keeps no taint. Let node 2 finish using the freed slot.")
        ctx.wait(f"{ctx.b.name} to update", ctx.updated(ctx.b))
    view = ctx.monitor.latest()["nodes"][ctx.a.name]
    ctx.expect("didn't answer the stage request" in view["reason"], f"{ctx.a.name} is held because its agent didn't answer",
               view["reason"])
    ctx.expect(not view["heldApp"], f"the hold keeps only {ctx.a.name} from updating, not its app", view["heldApp"])
    ctx.expect(not view["tainted"] and not view["request"], f"{ctx.a.name} has no taint and no request",
               str(view))
    ctx.expect(not view["endGrant"], f"centerpivot ended {ctx.a.name}'s grant", str(view))
    seen = phases_seen(ctx.monitor.all(), ctx.b.name)
    first_a_held = next(i for i, s in enumerate(ctx.monitor.all()) if s["nodes"][ctx.a.name]["phase"] == "Held")
    b_before = {s["nodes"][ctx.b.name]["phase"] for s in ctx.monitor.all()[:first_a_held]}
    ctx.expect(not b_before & UPDATING_PHASES, f"{ctx.b.name} waited for the canary, {ctx.a.name}", str(seen))
    ctx.check_not_updated(ctx.a)
    instance = ctx.instances().get(view["machineId"], {})
    ctx.expect(instance.get("status") == nebraska.STATUS_ERROR, f"Nebraska has {ctx.a.name}'s update as failed, "
               "not in progress", nebraska.status_name(instance.get("status")))
    ctx.check_updated(ctx.b)
    ctx.check_one_instance_each([ctx.a, ctx.b])
    ctx.check_ready("True", "Reconciled", f"CenterPivotReady names {ctx.a.name}'s hold, which stops only it",
                    mentions=f"Machine {ctx.a.name} isn't updated while it's held")


@scenario("blocked-drain", "A drain a PodDisruptionBudget blocks past its deadline fails the attempt, "
                           "and the next attempt updates the node")
def blocked_drain(ctx: Context) -> None:
    ctx.step("Pause node 2 and deploy the workload. The initial budget allows eviction at the preflight check.")
    ctx.label(ctx.b, PAUSED_LABEL)
    ctx.deploy_workload()
    ctx.step("Enable centerpivot, then close the disruption budget as soon as node 1 stages. Watch the drain "
             "miss its deadline, the taint disappear, and Nebraska record a failed attempt.")
    with Monitor(ctx.e2e) as ctx.monitor:
        ctx.enable()
        # A PodDisruptionBudget that refuses at the check gets no grant, so it blocks once staging starts.
        ctx.wait(f"{ctx.a.name} to stage", ctx.phase(ctx.a, "Staging"))
        ctx.e2e.drain_budget(block=True)
        log("the PodDisruptionBudget lets no pod go")
        failed = ctx.wait(f"{ctx.a.name}'s drain to miss its deadline",
                          lambda s: s["nodes"][ctx.a.name]["attempts"] >= 1 and not s["nodes"][ctx.a.name]["endGrant"])
        view = failed["nodes"][ctx.a.name]
        reasons = {s["nodes"][ctx.a.name]["reason"] for s in ctx.monitor.all()}
        ctx.expect(any("drain missed its deadline" in reason for reason in reasons),
                   f"{ctx.a.name}'s attempt failed at the drain's deadline", str(sorted(reasons)))
        instance = ctx.instances().get(view["machineId"], {})
        ctx.expect(instance.get("status") == nebraska.STATUS_ERROR,
                   f"centerpivot ended {ctx.a.name}'s grant, which Nebraska has as failed",
                   nebraska.status_name(instance.get("status")))
        ctx.step("Restore minAvailable: 1. The next attempt can drain and reboot; node 2 remains paused.")
        ctx.e2e.drain_budget(block=False)
        log("the PodDisruptionBudget lets one pod go again")
        ctx.wait(f"{ctx.a.name} to update", ctx.updated(ctx.a))
    samples = ctx.monitor.all()
    ctx.check_rollout(samples, [ctx.a])
    after = [s["nodes"][ctx.a.name] for s in samples if s["nodes"][ctx.a.name]["attempts"] >= 1
             and s["nodes"][ctx.a.name]["phase"] == "Idle"]
    # The first Idle sample can precede the Node patch that removes the taint.
    ctx.expect(any(not v["tainted"] for v in after) and not any(v["tainted"] for v in after[1:]),
               f"{ctx.a.name}'s taint went with the failed attempt", f"Idle taints: {[v['tainted'] for v in after]}")
    ctx.check_updated(ctx.a)
    ctx.check_one_instance_each([ctx.a])
    seen = phases_seen(samples, ctx.b.name)
    ctx.expect(not set(seen) & UPDATING_PHASES, f"{ctx.b.name}, paused, got no slot", str(seen))
    ctx.check_not_updated(ctx.b)


@scenario("finalize-hold", "A node whose agent stops answering after it stages is held with its taint, which keeps "
                           "the policy's slot, so the other node waits until the hold is cleared; then both update")
def finalize_hold(ctx: Context) -> None:
    ctx.step("Make node 1 the canary and deploy the workload so its drain can be held open.")
    ctx.label(ctx.a, CANARY_LABEL)
    ctx.deploy_workload()
    ctx.step("Enable the rollout. At Staging, close the budget; at Draining, stop the agent and reopen the budget. "
             "Watch finalize go unanswered. The held canary keeps its taint and the policy's slot.")
    with Monitor(ctx.e2e) as ctx.monitor:
        ctx.enable()
        # The budget holds the drain up until the agent is stopped, so the agent can't finalize first.
        ctx.wait(f"{ctx.a.name} to stage", ctx.phase(ctx.a, "Staging"))
        ctx.e2e.drain_budget(block=True)
        ctx.wait(f"{ctx.a.name} to drain", ctx.phase(ctx.a, "Draining"))
        ctx.a.stop_agent()
        ctx.e2e.drain_budget(block=False)
        log(f"{ctx.a.name}'s agent is stopped, and its drain goes on")
        held = ctx.wait(f"{ctx.a.name} to be held", ctx.phase(ctx.a, "Held"))
        ctx.wait(f"the workloads {ctx.a.name}'s drain moved to recover", lambda s: s["nodes"][ctx.a.name]["workloads"] == 0)
        # The other node is due, so a free slot would be given within this.
        time.sleep(SCHEDULE_SECONDS)
        blocked = ctx.e2e.blocked()
        ctx.check_ready("True", "Reconciled", f"CenterPivotReady says {ctx.a.name}, held with its taint, keeps the slot",
                        mentions="keeps its taint, and its policy's update slot")
        # Cleared as a person would, once the agent works again, and once the hold has nothing left
        # to finish: Nebraska may acknowledge the grant's end a pass or two after the hold.
        ctx.step("Inspect the blocked metric and the canary's taint. Restart its agent before clearing the hold.")
        ctx.a.start_agent()
        ctx.wait(f"{ctx.a.name}'s hold to have nothing left to finish",
                 lambda s: settled_hold(s["nodes"][ctx.a.name]) and not s["nodes"][ctx.a.name]["request"],
                 SCHEDULE_SECONDS)
        # The monitor reads Machines before Nodes. A sample straddling clear_hold
        # can pair the old Held state with a legitimately untainted Node.
        holding = [s["nodes"][ctx.a.name] for s in ctx.monitor.all() if s["nodes"][ctx.a.name]["phase"] == "Held"]
        ctx.e2e.clear_hold(ctx.a.name, ctx.confirm)
        log(f"cleared {ctx.a.name}'s hold")
        ctx.wait("both nodes to update", lambda s: ctx.updated(ctx.a)(s) and ctx.updated(ctx.b)(s), 2 * UPDATE_SECONDS)
    samples = ctx.monitor.all()
    view = held["nodes"][ctx.a.name]
    ctx.expect("didn't answer the finalize request" in view["reason"],
               f"{ctx.a.name} is held because its agent didn't answer the finalize", view["reason"])
    ctx.expect(not view["heldApp"], f"the hold keeps only {ctx.a.name} from updating, not its app", view["heldApp"])
    # Both phases come from one Machine list. Check the other worker's slot
    # throughout the hold, including samples during interactive confirmation.
    while_held = [s for s in samples if s["nodes"][ctx.a.name]["phase"] == "Held"]
    # The state is written a moment before the Node, so only the last sample is sure to show the
    # request gone.
    ctx.expect(bool(holding) and all(node["tainted"] for node in holding) and not holding[-1]["request"],
               f"{ctx.a.name} kept its taint while held, since it may restart into the new version, and had no request",
               str(holding[-1:]))
    ctx.check_grant_ended(ctx.a, "when it was held")
    ctx.expect(not any(s["nodes"][ctx.b.name]["phase"] in UPDATING_PHASES for s in while_held) and "unavailable" in blocked,
               f"{ctx.b.name} got no slot while {ctx.a.name} was held with its taint, which uses the policy's one slot",
               f"{ctx.b.name}'s phases {phases_seen(while_held, ctx.b.name)}; updates blocked by {sorted(blocked)}")
    ctx.check_rollout(samples, [ctx.a, ctx.b])
    ctx.check_updated(ctx.a)
    ctx.check_updated(ctx.b)
    ctx.check_one_instance_each([ctx.a, ctx.b])
    ctx.check_ready("True", "Reconciled", "CenterPivotReady names no hold once it's cleared", excludes="held")


@scenario("boot-failure", "A node that can't boot the new version falls back and is held, which stops its app")
def boot_failure(ctx: Context) -> None:
    ctx.step("Mark node 1 as the canary. Its own check will take the first grant.")
    ctx.label(ctx.a, CANARY_LABEL)
    ctx.step("Enable the update and arm fail-next-boot during staging. Watch firmware fall back to the old copy "
             "and the Machine record a hold with an app ID.")
    failer: subprocess.Popen[str] | None = None
    try:
        with Monitor(ctx.e2e) as ctx.monitor:
            ctx.enable()
            # Staging downloads the image, so this is well before the restart it fails.
            ctx.wait(f"{ctx.a.name} to stage", ctx.phase(ctx.a, "Staging"))
            failer = ctx.a.popen_abupdate("--json", "fail-next-boot", "--timeout", "1800")
            log(f"{ctx.a.name}'s next boot will fail")
            held = ctx.wait(f"{ctx.a.name} to be held", ctx.phase(ctx.a, "Held"))
            output, _ = failer.communicate(timeout=300)
            ctx.expect(failer.returncode == 0, f"{ctx.a.name}'s first boot of the new version failed",
                       cluster.last_lines(output, 6))
            # The scheduler would give the slot within a check interval and its own interval.
            ctx.step("Inspect the booted version and the app-wide hold. Check that node 2 gets no slot.")
            time.sleep(parse_duration(SETTINGS["checkInterval"]) + 60)
    finally:
        if failer and failer.poll() is None:
            failer.kill()
            failer.communicate()
    view = held["nodes"][ctx.a.name]
    # Trident 0.30.0 doesn't see the fallback on ACL, and the agent reports the commit a success
    # (microsoft/trident#956). agent-info then shows the old version at the restart deadline, which
    # holds the app too (designs/centerpivot.md, section 4.9). Trident 0.31.0 sees it.
    detected = "didn't boot" in view["reason"]
    ctx.expect(detected or f"agent-info showing {ctx.target}" in view["reason"],
               f"{ctx.a.name} is held because it didn't boot {ctx.target}", view["reason"])
    ctx.expect(view["heldApp"] == (ctx.app.id if ctx.app else ""), "the hold stops the app", view["heldApp"])
    ctx.check_not_updated(ctx.a)
    seen = phases_seen(ctx.monitor.all(), ctx.b.name)
    ctx.expect(not set(seen) & UPDATING_PHASES, f"{ctx.b.name} got no slot while the app is held", str(seen))
    ctx.check_not_updated(ctx.b)
    if detected:
        instance = ctx.instances().get(view["machineId"], {})
        ctx.expect(instance.get("status") == nebraska.STATUS_ERROR, f"Nebraska has {ctx.a.name}'s update as failed",
                   nebraska.status_name(instance.get("status")))
    ctx.check_one_instance_each([ctx.a])
    ctx.check_ready("False", "UpdatesHeld", "CenterPivotReady is False: the hold stops the app",
                    mentions=f"while Machine {ctx.a.name} is held")


@scenario("rebuild", "A Machine whose Node is gone uses a slot, and a node rebuilt while it stages starts its "
                     "update over; both update from their new machines")
def rebuild(ctx: Context) -> None:
    if "configuration" not in ctx.e2e.record:
        raise StepError("this environment's VMs have no MachineConfiguration; `down`, then `up` again")
    ctx.step("Mark the canary and publish an OnDelete configuration with one changed label. Inspect the Nodes "
             "before either is replaced.")
    ctx.label(ctx.a, CANARY_LABEL)
    number = ctx.e2e.publish_rebuild()
    machines = {vm.name: vm.machine() for vm in (ctx.a, ctx.b)}
    # The other node's Node goes before centerpivot is on, so there's no pass in which its slot is
    # free. Its Machine, without a Node, is managed only through its configuration's labels.
    ctx.step("Assign the new version and delete node 2 before enabling the rollout. Its missing Node consumes a "
             "slot. Once it returns, delete node 1 during staging. Watch the old request end at the UID change.")
    ctx.e2e.rebuild(ctx.b, number)
    with Monitor(ctx.e2e) as ctx.monitor:
        ctx.enable(observe_rebuild=True, **REBUILD_SETTINGS)
        # The canary gets the slot once the other Node is Ready, and stages for seconds, so it's
        # watched for while the other node's new machine gets centerpivot's image.
        with concurrent.futures.ThreadPoolExecutor(1) as pool:
            loading = pool.submit(ctx.e2e.after_rebuild, ctx.b, machines[ctx.b.name])
            staging = ctx.wait(f"{ctx.a.name} to stage", lambda s: caught_staging(ctx.a.name, s, ctx.target))
            stage = update_id(staging["nodes"][ctx.a.name]["request"])
            uid = ctx.e2e.rebuild(ctx.a, number)
            loading.result()
        ctx.wait(f"{ctx.a.name}'s update to end with its rebuild",
                 lambda s: "rebuilt" in s["nodes"][ctx.a.name]["reason"], REBUILD_SECONDS)
        ctx.e2e.after_rebuild(ctx.a, machines[ctx.a.name])
        ctx.step("Inspect the replacement Nodes. Let both finish; their new requests must not reuse the old stage ID.")
        ctx.wait("both nodes to update", lambda s: ctx.updated(ctx.a)(s) and ctx.updated(ctx.b)(s), 2 * UPDATE_SECONDS)
    samples = ctx.monitor.all()
    rebuilt = [s["nodes"][ctx.a.name] for s in samples
               if s["nodes"][ctx.a.name]["exists"] and s["nodes"][ctx.a.name]["uid"] != uid]
    ctx.expect(bool(rebuilt) and all(update_id(node["request"]) != stage for node in rebuilt),
               f"{ctx.a.name}'s new Node never got the request of the update its old Node started",
               str([update_id(node["request"]) for node in rebuilt][:5]))
    ctx.check_grant_ended(ctx.a, "when its Node was rebuilt")
    for vm in (ctx.a, ctx.b):
        ctx.check_updated(vm)
        ctx.check_agent_follows(vm, machines[vm.name])
    ctx.check_one_instance_each([ctx.a, ctx.b])


@scenario("next-grant", "The agent's report that a node updated takes a grant of the version the channel moved to "
                        "meanwhile, which centerpivot ends, without updating the node again")
def next_grant(ctx: Context) -> None:
    # Only the first node updates, and only once: it's paused as it finalizes, so no slot starts an
    # update to the later version, which no image has.
    ctx.step("Pause node 2. Only node 1 should ask Nebraska for this update.")
    ctx.label(ctx.b, PAUSED_LABEL)
    ctx.step("Enable centerpivot. As node 1 finalizes, pause future checks and move the channel to a later "
             "version of the same COSI. The agent's completion report can take that next grant.")
    later = later_version(ctx.target)
    with Monitor(ctx.e2e) as ctx.monitor:
        ctx.enable()
        assert ctx.app is not None
        ctx.wait(f"{ctx.a.name} to finalize", ctx.phase(ctx.a, "Finalizing", "Restarting"))
        ctx.label(ctx.a, PAUSED_LABEL)
        package = ctx.e2e.nebraska.add_package(
            ctx.app, version=later, base_url=ctx.front.image_url(""), filename=ctx.update["filename"],
            size=ctx.update["size"], sha384=ctx.update["sha384"])
        ctx.e2e.nebraska.point_channel(ctx.app, package)
        log(f"the channel offers {later} now, so the agent's report that {ctx.a.name} updated takes a grant of it")
        ctx.wait(f"{ctx.a.name} to update", ctx.updated(ctx.a))
    ctx.step("Inspect Nebraska and the Omaha reports: Complete for the installed version, then a new grant ended "
             "as failed. Check the NextGrantEnded event and that no second update was installed.")
    view = ctx.monitor.latest()["nodes"][ctx.a.name]
    ctx.expect(ctx.a.version() == ctx.target, f"{ctx.a.name} booted {ctx.target}", f"it runs {ctx.a.version()}")
    ctx.expect(not view["grant"] and not view["confirm"] and not view["endGrant"],
               f"{ctx.a.name} has no grant left, and none to end", str(view))
    history = ctx.instances().get(view["machineId"], {}).get("history", [])
    names = str([nebraska.status_name(status) for status in history])
    after = history[history.index(nebraska.STATUS_COMPLETE) + 1:] if nebraska.STATUS_COMPLETE in history else []
    ctx.expect(nebraska.STATUS_UPDATE_GRANTED in after,
               f"Nebraska granted {ctx.a.name} {later} after its update completed", names)
    taken = report_grants(ctx.front.omaha[ctx.omaha_start:], view["machineId"])
    ctx.expect(later in taken, f"the agent's report that {ctx.a.name} updated, with its update check, took that grant",
               str(taken))
    ctx.expect(after[-1:] == [nebraska.STATUS_ERROR], "centerpivot ended that grant, which Nebraska has as failed", names)
    ended = ctx.e2e.kubectl_json("get", "events", "-A", "--field-selector", "reason=NextGrantEnded")
    ctx.expect(any((event.get("involvedObject") or {}).get("name") == ctx.a.name and happened_since(event, ctx.started)
                   for event in ended.get("items", [])),
               f"an Event on {ctx.a.name} says why its grant was ended", "")
    seen = phases_seen(ctx.monitor.all(), ctx.b.name)
    ctx.expect(not set(seen) & UPDATING_PHASES, f"the paused {ctx.b.name} got no slot", str(seen))
    ctx.check_one_instance_each([ctx.a])


# ---------------------------------------------------------------------------------------------
# Commands: run and test


def run_scenarios(names: list[str]) -> int:
    with exclusive():
        e2e = E2E.load()
        if "nodes" not in e2e.record:
            die("up didn't finish; `down`, then `up` again")
        # With the environment held, before anything changes: the run would replace Nebraska's
        # database under the demo.
        refuse_while_serving()
        return run_held(e2e, names)


def run_held(e2e: E2E, names: list[str]) -> int:
    """Run the scenarios, with the environment held."""
    run_dir = RUNS / stamp()
    results: list[dict[str, Any]] = []
    stopped = False

    def stop() -> None:
        """After an interrupt, or anything else that ends the run early, give no new update slots,
        as the Site may still give them, as after a walk. An update under way keeps its app and
        deadlines, so it can finish."""
        nonlocal stopped
        if stopped:
            return
        stopped = True
        try:
            e2e.stop_new_updates()
        except StepError as error:
            log(f"warning: new updates may still start: {error}")

    try:
        e2e.cluster.ensure()
        e2e.nebraska.start()
        tls = serve.make_tls(TLS_DIR, [f"IP:{e2e.spec.gateway}"], run=host_run, log=log)
        with serve.Front(host=e2e.spec.gateway, port=FRONT_PORT, tls=tls, upstream=e2e.nebraska.url,
                         public_host=e2e.spec.gateway, log=log) as front:
            front.serve_image(e2e.record["update"]["filename"], Path(e2e.record["update"]["path"]))
            for name in names:
                description, func = SCENARIOS[name]
                log(f"scenario {name}: {description}")
                ctx = Context(e2e, front, name, run_dir / name)
                started = time.monotonic()
                try:
                    ctx.reset()
                    func(ctx)
                except StepError as error:
                    ctx.expect(False, "the scenario ran to its end", str(error))
                except BaseException:
                    # Before the diagnostics, which take a while.
                    stop()
                    raise
                finally:
                    ctx.write()
                    if ctx.failed():
                        e2e.collect(ctx.directory / "diagnostics")
                    else:
                        e2e.collect(ctx.directory / "diagnostics", vms=False)
                log(f"scenario {name}: {'FAILED' if ctx.failed() else 'passed'} in {int(time.monotonic() - started) // 60}m")
                results.extend(ctx.results)
        # Turning centerpivot off through the operator would uninstall it.
        try:
            e2e.activate(e2e.paused_policy())
            paused = True
        except StepError as error:
            log(f"error: centerpivot is still on: {error}")
            paused = False
    except BaseException:
        stop()
        raise
    finally:
        run_dir.mkdir(parents=True, exist_ok=True)
        (run_dir / "results.json").write_text(json.dumps(results, indent=1) + "\n")
    failed = [result for result in results if not result["ok"]]
    log(f"{len(results) - len(failed)} of {len(results)} checks passed; the artifacts are in {run_dir}")
    for result in failed:
        log(f"FAIL: {result['scenario']}: {result['check']}: {result['detail']}")
    return 1 if failed or not paused else 0


def cmd_run(args: argparse.Namespace) -> None:
    unknown = [name for name in args.scenarios if name not in SCENARIOS]
    if unknown:
        die(f"there's no scenario {', '.join(unknown)}; `scenarios` lists them")
    sys.exit(run_scenarios(args.scenarios or list(SCENARIOS)))


def cmd_test(args: argparse.Namespace) -> None:
    # Checked before the teardown below can run: an environment this run didn't make stays.
    problem = unclaimed(STATE)
    if problem:
        die(problem)
    try:
        cmd_up(args)
        code = run_scenarios(["rolling"] if getattr(args, "external_trident", False) else list(SCENARIOS))
    finally:
        if not args.keep:
            cmd_down(args)
    sys.exit(code)


def cmd_scenarios(_: argparse.Namespace) -> None:
    for name, (description, _func) in SCENARIOS.items():
        print(f"{name:14} {description}")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="centerpivot_e2e.py", description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True, metavar="COMMAND")
    direct = "install centerpivot and machina from their manifests, not through the operator"
    up_command = commands.add_parser("up", help="build, start, and join everything")
    up_command.add_argument("--direct", action="store_true", help=direct)
    up_command.set_defaults(func=cmd_up)
    run = commands.add_parser("run", help="run scenarios, all by default")
    run.add_argument("scenarios", nargs="*", metavar="SCENARIO", help=f"one of {', '.join(SCENARIOS)}")
    run.set_defaults(func=cmd_run)
    test = commands.add_parser("test", help="up, run every scenario, and down")
    test.add_argument("--keep", action="store_true", help="leave the environment up afterward")
    test.add_argument("--direct", action="store_true", help=direct)
    test.add_argument("--external-trident", action="store_true",
                      help="run rolling with a host-selected Trident prefix (implies --direct)")
    test.set_defaults(func=cmd_test)
    commands.add_parser("status", help="show the VMs and nodes").set_defaults(func=cmd_status)
    commands.add_parser("scenarios", help="list the scenarios").set_defaults(func=cmd_scenarios)
    commands.add_parser("down", help="remove everything but the runs' artifacts").set_defaults(func=cmd_down)
    return parser


def terminated(signum: int, _frame: object) -> None:
    """Unwind on SIGTERM, as on Ctrl-C, so a run stops new updates and releases what it holds."""
    raise SystemExit(128 + signum)


def main() -> None:
    signal.signal(signal.SIGTERM, terminated)
    args = build_parser().parse_args()
    try:
        args.func(args)
    except StepError as error:
        die(str(error), 1)


if __name__ == "__main__":
    main()
