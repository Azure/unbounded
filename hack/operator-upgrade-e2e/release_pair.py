# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""Qualify a staged managed and guest upgrade on the dedicated kind + VM cluster."""

import argparse
from functools import cache
import hashlib
from ipaddress import ip_address, ip_network
import json
import os
from pathlib import Path
import subprocess
import tarfile
import time

from compatibility import AGENT, DIGEST, check_digest


PHASES = ("source", "managed", "worker", "complete")
STANDARD = {"unbounded-operator", "unbounded-net-controller", "unbounded-net-node",
            "machina-controller", "gantry", "token-refresher"}
# These standalone or opt-in workloads are not installed by the standard Sites.
EXCLUDED = {("Deployment", "azure-machine-ops-controller"), ("DaemonSet", "gantry-overlaybd-config"),
            ("Deployment", "inventory-viewer"), ("Deployment", "inventory-aggregator"),
            ("CronJob", "inventory-inspector"), ("Deployment", "centerpivot"), ("DaemonSet", "centerpivot-node-info")}
CONFIGS = {
    "unbounded-operator-config": ("operator", ["unbounded-operator"]),
    "machina-config": ("machina", ["machina-controller"]),
    "unbounded-net-config": ("net", ["unbounded-net-controller", "unbounded-net-node"]),
    "token-refresher": ("token-refresher", ["token-refresher"]),
    "gantry-config": ("gantry", ["gantry"]),
}
SERVICES = {"unbounded-operator-webhook": "unbounded-operator", "machina-controller": "machina-controller",
            "unbounded-net-controller": "unbounded-net-controller"}
BINDING = "unbounded-bootstrapper-node-autoapprove"
CONTROL = "operator-pair-control-plane"
KIND_WORKER = "operator-pair-worker"
GATEWAY = "unbounded-cloud.io/unbounded-net-gateway"
GW_NODE, GW_IP = "operator-pair-gateway", "192.168.100.11"
SYSTEM = "unbounded-system"
VM_IP = "192.168.100.10"
CONTROL_IP = "192.168.100.2"
CONTROL_POOL, KIND_POOL = "10.244.0.0/24", "10.244.1.0/24"
INITIAL_WORKER_POOL, INITIAL_GATEWAY_POOL = "10.244.2.0/24", "10.244.3.0/24"
KIND_IP = "192.168.100.3"


def require(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def versions(phase):
    source, target = os.environ["PAIR_SOURCE"], os.environ["PAIR_TARGET"]
    index = PHASES.index(phase)
    return tuple(target if index >= step else source for step in (1, 2, 3))


def run(*args, stdin=None, timeout=30):
    # Do not echo CLI output, kubeconfig paths or bootstrap material into CI logs.
    try:
        return subprocess.run(args, input=stdin, text=True, capture_output=True,
                              timeout=timeout, check=True).stdout.strip()
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
        raise RuntimeError(f"{Path(args[0]).name} {args[1]} failed ({type(exc).__name__})") from None


def kubectl(*args, **kwargs):
    return run("kubectl", *args, **kwargs)


def get(resource, *args):
    return json.loads(kubectl("get", resource, *args, "-o", "json"))


def wait(check, seconds=300):
    deadline = time.monotonic() + seconds
    while True:
        try:
            return check()
        except RuntimeError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(5)


def ready(obj):
    return (not obj["metadata"].get("deletionTimestamp")
            and any(c["type"] == "Ready" and c["status"] == "True"
                    for c in obj.get("status", {}).get("conditions", [])))


def check_node(node, site, ip, pool):
    status = node["status"]
    version = os.environ["PAIR_KUBERNETES"]
    info = status.get("nodeInfo", {})
    require((info.get("operatingSystem"), info.get("architecture")) == ("linux", "amd64"),
            f"{site} node must run linux/amd64")
    require(ready(node) and status["nodeInfo"]["kubeletVersion"] == version,
            f"{site} node must be Ready with kubelet {version}")
    addresses = [a["address"] for a in status.get("addresses", []) if a["type"] == "InternalIP"]
    allocated = node["spec"].get("podCIDR")
    name = node["metadata"]["name"]
    require(ip in addresses, f"{name}: expected InternalIP {ip}, got {addresses}")
    require(allocated == pool, f"{name}: expected Pod CIDR {pool}, got {allocated}")


def worker(nodes, containers):
    require(len(nodes) == 4 and containers == {CONTROL, KIND_WORKER}, "expected two kind nodes and two VMs")
    for node in nodes:
        meta = node["metadata"]
        labels = meta["labels"]
        require((labels.get(GATEWAY) == "true") == (meta["name"] == GW_NODE),
                "only the dedicated VM may match gw-main")
        if meta["name"] == CONTROL:
            require("node-role.kubernetes.io/control-plane" in labels
                    and labels.get("unbounded-cloud.io/site") == "cluster", "expected cluster Site control plane")
            check_node(node, "cluster", CONTROL_IP, CONTROL_POOL)
        elif meta["name"] == KIND_WORKER:
            require(labels.get("unbounded-cloud.io/site") == "cluster"
                    and "node-role.kubernetes.io/control-plane" not in labels, "expected non-gateway kind worker")
            check_node(node, "cluster", KIND_IP, KIND_POOL)
        elif meta["name"] == GW_NODE:
            require(labels.get("unbounded-cloud.io/site") == "gateway"
                    and "node-role.kubernetes.io/control-plane" not in labels, "expected gateway Site VM")
            check_node(node, "gateway", GW_IP, os.environ["PAIR_GATEWAY_CIDR"])
        else:
            require("node-role.kubernetes.io/control-plane" not in labels
                    and labels.get("unbounded-cloud.io/site") == "default", "expected default Site worker")
            check_node(node, "default", VM_IP, os.environ["PAIR_WORKER_CIDR"])
    names = {n["metadata"]["name"] for n in nodes}
    fixed = containers | {GW_NODE}
    require(fixed < names and len(names) == 4, "missing kind node or VM")
    return (names - fixed).pop()


def identity(sites, nodes):
    return {"sites": sites, "nodes": {n["metadata"]["name"]: n["metadata"]["uid"] for n in nodes},
            "cidrs": {n["metadata"]["name"]: n["spec"]["podCIDR"] for n in nodes}}


def check_identity(before, current):
    require(before == current, "Site or Node replaced during upgrade")


def containers(spec):
    return {c["name"]: c["image"] for c in spec.get("initContainers", []) + spec["containers"]}


def contains_pod_spec(value):
    if isinstance(value, dict):
        return "containers" in value or any(contains_pod_spec(child) for child in value.values())
    return isinstance(value, list) and any(contains_pod_spec(child) for child in value)


def inventory(documents, images, expected=STANDARD):
    bom = {i["reference"]: i for i in images}
    result = {}
    for doc in documents:
        if not doc:
            continue
        kind = doc["kind"]
        if kind == "CustomResourceDefinition":
            continue  # OpenAPI properties describe fields, not deployed containers.
        if kind not in ("Deployment", "DaemonSet", "StatefulSet", "ReplicaSet",
                        "ReplicationController", "Pod", "Job", "CronJob"):
            require(not kind.endswith("List") and not contains_pod_spec(doc.get("spec")),
                    f"unclassified release workload format: {kind}")
            continue
        name = doc["metadata"]["name"]
        if (doc["kind"], name) in EXCLUDED:
            continue
        require(name in expected and doc["kind"] in ("Deployment", "DaemonSet"),
                f"unclassified release workload: {doc['kind']}/{name}")
        require(name not in result, f"duplicate release manifest: {name}")
        template = containers(doc["spec"]["template"]["spec"])
        require(template and all(ref in bom for ref in template.values()), f"{name}: image absent from BOM")
        result[name] = (doc["kind"], {key: bom[ref] for key, ref in template.items()})
    require(result.keys() == expected, f"missing release manifests: {sorted(expected - result.keys())}")
    return result


def release_inventory(folder, release):
    import yaml

    archive = folder / f"unbounded-manifests-{folder.name}.tar.gz"
    check_digest(archive, release["assets"][archive.name])
    with tarfile.open(archive, "r:gz") as tar:
        documents = [doc for member in tar if member.isfile() and member.name.endswith((".yaml", ".yml"))
                     and "/examples/" not in member.name
                     for doc in yaml.safe_load_all(tar.extractfile(member)) if doc]
    required = {("ConfigMap", n) for n in CONFIGS} | {("Service", n) for n in SERVICES}
    required.add(("ClusterRoleBinding", BINDING))
    resources = {}
    for doc in documents:
        key = (doc["kind"], doc["metadata"]["name"])
        if key in required:
            require(key not in resources, f"duplicate release resource: {key}")
            resources[key] = doc
    require(resources.keys() == required, f"missing release resources: {required - resources.keys()}")
    return inventory(documents, release["images"]), resources


def controller(obj):
    return next((r["uid"] for r in obj["metadata"].get("ownerReferences", []) if r.get("controller")), None)


def rollout(obj, images):
    meta, spec, status = obj["metadata"], obj["spec"], obj.get("status", {})
    name = meta["name"]
    require(not meta.get("deletionTimestamp") and status.get("observedGeneration") == meta["generation"]
            and containers(spec["template"]["spec"]) == images, f"{name}: waiting for observed template")
    if obj["kind"] == "Deployment":
        desired = spec["replicas"]
        require(desired > 0 and all(status.get(key) == desired for key in
                ("replicas", "updatedReplicas", "readyReplicas", "availableReplicas")),
                f"{name}: incomplete rollout")
        return desired
    require(all(status.get(key) == 4 for key in ("desiredNumberScheduled", "currentNumberScheduled",
                "updatedNumberScheduled", "numberReady", "numberAvailable")), f"{name}: incomplete rollout")
    return 4


@cache
def platform_digest(ref):
    index = json.loads(run("docker", "buildx", "imagetools", "inspect", "--raw", ref))
    matches = [m["digest"] for m in index["manifests"]
               if m.get("platform", {}).get("os") == "linux" and m["platform"].get("architecture") == "amd64"]
    require(len(matches) == 1, "expected one linux/amd64 manifest")
    return matches[0]


def running_digest(image, image_id):
    digest = image_id.split("@")[-1]
    require(DIGEST.fullmatch(digest), "missing running image digest")
    if digest != image["digest"]:
        # Some runtimes return the selected platform manifest, not the OCI index.
        require("index" in image.get("mediaType", "") or "manifest.list" in image.get("mediaType", ""),
                "running image digest mismatch")
        ref = image["reference"].rsplit(":", 1)[0] + "@" + image["digest"]
        require(digest == platform_digest(ref), "running platform digest mismatch")
    return digest


def owned_pods(obj, objects):
    uid = obj["metadata"]["uid"]
    owners = {uid}
    if obj["kind"] == "Deployment":
        owners = {r["metadata"]["uid"] for r in objects if r["kind"] == "ReplicaSet" and controller(r) == uid}
    return [p for p in objects if p["kind"] == "Pod" and controller(p) in owners]


def managed(expected, objects):
    resources = [o for o in objects if o["kind"] in ("Deployment", "DaemonSet", "StatefulSet")]
    workloads = {o["metadata"]["name"]: o for o in resources}
    require(len(resources) == len(expected) and workloads.keys() == expected.keys(),
            f"unexpected workload inventory: {sorted(workloads.keys() ^ expected.keys())}")
    result = {}
    for name, (kind, images) in expected.items():
        obj = workloads[name]
        require(obj["kind"] == kind, f"{name}: wrong workload kind")
        template = {key: image["reference"] for key, image in images.items()}
        desired = rollout(obj, template)
        pods = owned_pods(obj, objects)
        require(len(pods) == desired, f"{name}: missing or extra owned pods")
        if kind == "DaemonSet":
            require({p["spec"].get("nodeName") for p in pods} == {CONTROL, KIND_WORKER, GW_NODE, "operator-pair-vm"},
                    f"{name}: incomplete node coverage")
        observed = {}
        for pod in pods:
            require(ready(pod) and containers(pod["spec"]) == template, f"{name}: stale or unready pod")
            status = pod["status"]
            live = {s["name"]: s for s in status.get("containerStatuses", [])
                    if s.get("ready") and "running" in s.get("state", {})}
            live.update({s["name"]: s for s in status.get("initContainerStatuses", [])
                         if s.get("state", {}).get("terminated", {}).get("exitCode") == 0})
            require(live.keys() == images.keys(), f"{name}: missing active containers")
            for key, image in images.items():
                digest = running_digest(image, live[key].get("imageID", ""))
                entry = observed.setdefault(key, {"reference": template[key], "digest": image["digest"], "running": []})
                if digest not in entry["running"]:
                    entry["running"].append(digest)
        result[name] = observed
    return result


def sites(reconciled=False):
    result = {}
    for name in ("cluster", "default", "gateway"):
        site = get(f"sites.unbounded-cloud.io/{name}")
        spec = site["spec"]
        require(not site["metadata"].get("deletionTimestamp")
                and spec.get("manageCniPlugin") is (name != "cluster"), f"invalid {name} Site")
        if name != "cluster":
            rules = spec.get("podCidrAssignments") or []
            require(len(rules) == 1 and rules[0].get("assignmentEnabled") is False,
                    "Kubernetes must remain the sole VM Pod CIDR allocator")
            if reconciled:
                pool = os.environ["PAIR_GATEWAY_CIDR" if name == "gateway" else "PAIR_WORKER_CIDR"]
                require(rules[0].get("cidrBlocks") == [pool], f"{name}: Site CIDR drift")
        if reconciled:
            conditions = {c["type"] for c in site.get("status", {}).get("conditions", [])
                          if c["status"] == "True" and c.get("reason") == "Reconciled"
                          and c.get("observedGeneration") == site["metadata"]["generation"]}
            require({"NetReady", "MachinaReady", "GantryReady", "TokenRefresherReady"} <= conditions,
                    f"{name}: components not reconciled")
        result[name] = site["metadata"]["uid"]
    return result


def check_gateway():
    pool = get("gatewaypools.net.unbounded-cloud.io/gw-main")
    nodes = pool.get("status", {}).get("nodes") or []
    require(pool["spec"].get("type") == "Internal" and len(nodes) == 1 and nodes[0]["name"] == GW_NODE
            and GW_IP in (nodes[0].get("internalIPs") or [])
            and nodes[0].get("podCIDRs") == [os.environ["PAIR_GATEWAY_CIDR"]], "missing internal gateway")
    bridge = get("sitepeerings.net.unbounded-cloud.io/vm-bridge")["spec"]
    require(bridge.get("meshNodes") is False and set(bridge["sites"]) == {"cluster", "default", "gateway"},
            "unexpected Site peering")
    for site, protocol in (("cluster", "None"), ("default", "WireGuard")):
        assignment = get(f"sitegatewaypoolassignments.net.unbounded-cloud.io/{site}")["spec"]
        require(assignment.get("gatewayPools") == ["gw-main"] and assignment.get("tunnelProtocol") == protocol,
                f"{site}: unexpected gateway assignment")


def check_service(service, spec, pods, slices):
    name = service["metadata"]["name"]
    selector = spec.get("selector") or {}
    live = service["spec"]
    require((live.get("selector") or {}) == selector and live.get("ports") == spec["ports"]
            and live.get("type", "ClusterIP") == spec.get("type", "ClusterIP"), f"{name}: Service drift")
    # The selectorless net Service publishes just the leader, not every replica.
    for port in spec["ports"]:
        backends = set()
        for pod in pods:
            require(ready(pod) and selector.items() <= pod["metadata"].get("labels", {}).items(),
                    f"{name}: selector misses a ready pod")
            target = port["targetPort"]
            for container in pod["spec"]["containers"]:
                for p in container.get("ports", []):
                    if target in (p.get("name"), p["containerPort"]) and p.get("protocol", "TCP") == port["protocol"]:
                        backends.add((pod["metadata"]["uid"], pod["status"]["podIP"], p["containerPort"]))
        found = set()
        for item in slices:
            meta = item["metadata"]
            if meta.get("labels", {}).get("kubernetes.io/service-name") != name or meta.get("deletionTimestamp"):
                continue
            for p in item.get("ports") or []:
                if p.get("name") != port["name"] or p.get("protocol", "TCP") != port["protocol"]:
                    continue
                for endpoint in item.get("endpoints") or []:
                    if endpoint.get("conditions", {}).get("ready") is False:
                        continue
                    ref = endpoint.get("targetRef") or {}
                    require(ref.get("kind") == "Pod", f"{name}: endpoint does not target a Pod")
                    found.update((ref.get("uid"), ip, p["port"]) for ip in endpoint["addresses"])
        require(found and found <= backends and len(found) == (len(pods) if selector else 1),
                f"{name}: missing, stale or extra ready endpoints")


def check_config(config, manifest, component, consumers):
    name = config["metadata"]["name"]
    data = config.get("data") or {}
    expected = manifest["data"]
    if component == "machina":
        import yaml

        # The operator rewrites just the advertised endpoint, reformatting the YAML.
        info = get("configmap/cluster-info", "-n", "kube-public")
        endpoint = yaml.safe_load(info["data"]["kubeconfig"])["clusters"][0]["cluster"]["server"]
        desired = yaml.safe_load(expected["config.yaml"])
        desired["apiServerEndpoint"] = endpoint
        require(data.keys() == expected.keys() and yaml.safe_load(data["config.yaml"]) == desired,
                "machina: incorrect advertised endpoint or config")
    else:
        require(data == expected, f"{name}: stale config")
    require(config.get("binaryData") == manifest.get("binaryData"), f"{name}: unexpected binary config")

    # Go encoding/json sorts maps but retains struct field order and nil maps.
    def encode(values):
        return json.dumps(values, sort_keys=True, ensure_ascii=False, separators=(",", ":"))

    payload = encode(data)
    if component not in ("operator", "token-refresher"):
        payload = '{"data":' + payload + ',"binaryData":' + encode(config.get("binaryData")) + '}'
    for char in "&<>\u2028\u2029":
        payload = payload.replace(char, f"\\u{ord(char):04x}")
    digest = hashlib.sha256(payload.encode()).hexdigest()
    key = f"unbounded-cloud.io/{component}-config-hash"
    require(consumers and all(c["metadata"].get("annotations", {}).get(key) == digest for c in consumers),
            f"{name}: stale rollout hash")


def check_resources(resources, objects):
    workloads = {o["metadata"]["name"]: o for o in objects if o["kind"] in ("Deployment", "DaemonSet")}
    slices = get("endpointslices.discovery.k8s.io", "-n", SYSTEM)["items"]
    for (kind, name), manifest in resources.items():
        live = get(f"{kind.lower()}/{name}", "-n", SYSTEM)
        require(not live["metadata"].get("deletionTimestamp"), f"deleting {name}")
        if kind == "Service":
            pods = owned_pods(workloads[SERVICES[name]], objects)
            check_service(live, manifest["spec"], pods, slices)
        elif kind == "ConfigMap":
            component, names = CONFIGS[name]
            consumers = []
            for workload in names:
                obj = workloads[workload]
                consumers.extend([obj["spec"]["template"], *owned_pods(obj, objects)])
            check_config(live, manifest, component, consumers)
        else:
            require(live.get("roleRef") == manifest["roleRef"] and live.get("subjects") == manifest["subjects"],
                    "bootstrap binding drift")


def check_proxies(nodes, objects):
    # Net creates a DaemonSet for each Site with allocation enabled, even
    # when the provider covers every node and the fallback must stay idle.
    app = "unbounded-net-kube-proxy"
    managed_label = "net.unbounded-cloud.io/kube-proxy"
    site = "unbounded-cloud.io/site"
    matches = [o for o in objects if o["kind"] == "DaemonSet" and o["metadata"]["name"] == app + "-cluster"]
    require(len(matches) == 1, "expected exactly one cluster fallback kube-proxy DaemonSet")
    fallback = matches[0]
    meta, spec, status = fallback["metadata"], fallback["spec"], fallback.get("status", {})
    selector = {"app.kubernetes.io/name": app, site: "cluster"}
    labels = {**selector, "app.kubernetes.io/component": "kube-proxy"}
    template = spec["template"]
    pod_spec = template["spec"]
    require(not meta.get("deletionTimestamp") and status.get("observedGeneration") == meta["generation"]
            and labels.items() <= meta.get("labels", {}).items()
            and labels.items() <= template["metadata"].get("labels", {}).items()
            and spec["selector"] == {"matchLabels": selector}
            and pod_spec.get("nodeSelector") == {site: "cluster", managed_label: "managed"}
            and not pod_spec.get("affinity") and pod_spec.get("hostNetwork") is True
            and pod_spec.get("serviceAccountName") == app, "invalid cluster fallback kube-proxy template")
    require(all(status.get(key) == 0 for key in ("desiredNumberScheduled", "currentNumberScheduled",
                                                "numberMisscheduled", "numberReady"))
            and all(status.get(key, 0) == 0 for key in ("updatedNumberScheduled", "numberAvailable", "numberUnavailable"))
            and all(managed_label not in n["metadata"]["labels"] for n in nodes),
            "fallback kube-proxy must not target any node")
    for obj in objects:
        if obj["kind"] == "Pod":
            require(controller(obj) != meta["uid"] and obj["metadata"].get("labels", {}).get("app.kubernetes.io/name") != app
                    and "kube-proxy" not in containers(obj["spec"]), "unexpected fallback kube-proxy pod")

    provider = get("daemonset/kube-proxy", "-n", "kube-system")
    provider_labels = {"k8s-app": "kube-proxy"}
    provider_template = provider["spec"]["template"]
    provider_spec = provider_template["spec"]
    require(provider["spec"]["selector"] == {"matchLabels": provider_labels}
            and provider_labels.items() <= provider_template["metadata"]["labels"].items()
            and provider_spec.get("nodeSelector") == {"kubernetes.io/os": "linux"}
            and provider_spec.get("hostNetwork") is True and not provider_spec.get("affinity")
            and all(n["metadata"]["labels"].get("kubernetes.io/os") == "linux" for n in nodes)
            and provider.get("status", {}).get("numberMisscheduled") == 0, "invalid provider kube-proxy coverage")
    image = containers(provider_spec).get("kube-proxy")
    require(image and containers(pod_spec) == {"kube-proxy": image, "kube-proxy-bootstrap": image}
            and [c["name"] for c in pod_spec.get("initContainers", [])] == ["kube-proxy-bootstrap"]
            and [c["name"] for c in pod_spec["containers"]] == ["kube-proxy"]
            and "--cluster-cidr=10.244.0.0/23" in pod_spec["containers"][0].get("command", []),
            "fallback kube-proxy must use provider image and cluster Site CIDR")
    desired = rollout(provider, {"kube-proxy": image})
    uid = provider["metadata"]["uid"]
    pods = [p for p in get("pods", "-n", "kube-system")["items"]
            if controller(p) == uid or provider_labels.items() <= p["metadata"].get("labels", {}).items()
            or "kube-proxy" in containers(p["spec"])]
    require(len(pods) == desired and {p["spec"].get("nodeName") for p in pods} == {n["metadata"]["name"] for n in nodes}
            and all(controller(p) == uid and ready(p) and provider_labels.items() <= p["metadata"].get("labels", {}).items()
                    and containers(p["spec"]) == {"kube-proxy": image} for p in pods),
            "expected one Ready provider kube-proxy pod on every node")
    return fallback


def snapshot(expected):
    nodes = get("nodes")["items"]
    vm = worker(nodes, set(run("kind", "get", "nodes", "--name", "operator-pair").split()))
    kindnet = get("pods", "-n", "kube-system", "-l", "app=kindnet")["items"]
    require(len(kindnet) == 2 and all(ready(p) for p in kindnet)
            and {p["spec"].get("nodeName") for p in kindnet} == {CONTROL, KIND_WORKER},
            "kindnet must run only on the two kind nodes")
    objects = get("deployments,daemonsets,statefulsets,replicasets,pods", "-n", SYSTEM)["items"]
    fallback = check_proxies(nodes, objects)
    objects = [o for o in objects if o is not fallback]
    workloads, resources = expected
    components = managed(workloads, objects)
    check_resources(resources, objects)
    check_gateway()
    return identity(sites(reconciled=True), nodes), vm, components


def poll_timeout(deadline):
    remaining = 10 if deadline is None else deadline - time.monotonic()
    require(remaining > 0, "health poll expired")
    return min(10, remaining)


def network_status(address, deadline=None):
    raw = run("curl", "--fail", "--silent", "--noproxy", "*", "--max-time", "10",
              f"http://{address}:9998/status/json", timeout=poll_timeout(deadline))
    try:
        status = json.loads(raw)
        require(isinstance(status, dict), "invalid net-node status")
        return status
    except ValueError:
        raise RuntimeError("invalid net-node status") from None


def report_gateway(vm):
    for address, remote in ((VM_IP, GW_NODE), (GW_IP, vm)):
        try:
            status = network_status(address)
        except RuntimeError:
            print(address, "net-node status unavailable")
            continue
        peers = status.get("peers") or []
        info = status.get("nodeInfo") or {}
        print(address, "gateway:", info.get("isGateway"), "site:", info.get("siteName"),
              "total peers:", len(peers), "error types:",
              [e.get("type") for e in status.get("nodeErrors") or []])
        matches = [p for p in peers if p.get("name") in (remote, remote + "/assignment/gw-main")]
        print(address, "matching peers:", len(matches))
        for peer in matches:
            tunnel = peer.get("tunnel") or {}
            health = peer.get("healthCheck") or {}
            print(address, "protocol:", tunnel.get("protocol"), "interface:", tunnel.get("interface"),
                  "health enabled:", health.get("enabled"), "state:", health.get("status"),
                  "rx bytes:", tunnel.get("rxBytes"), "tx bytes:", tunnel.get("txBytes"))


def check_health_route(ssh, pool="PAIR_GATEWAY_CIDR", deadline=None):
    endpoint = str(ip_network(os.environ[pool])[1])
    route = run(*ssh, "ip", "-4", "route", "get", endpoint, timeout=poll_timeout(deadline)).split()
    require(any(key == "dev" and value == "unbounded0" for key, value in zip(route, route[1:])),
            "VM gateway health route bypasses unbounded0")


def check_vm_network(vm, deadline=None):
    # Query the host-network agent directly, not a controller cache or kindnet.
    status = network_status(VM_IP, deadline)
    info = status.get("nodeInfo") or {}
    require(info.get("name") == vm and info.get("siteName") == "default",
            "net-node status did not identify the VM and Site")
    count = (status.get("routingTable") or {}).get("managedRouteCount", 0)
    require(type(count) is int and count > 0, "VM net-node reports no installed managed routes")
    gateways = [p for p in status.get("peers") or [] if p.get("peerType") == "gateway"]
    require(gateways, "VM net-node: no gateway peer")
    expected = [p for p in gateways if p.get("name") == GW_NODE and p.get("siteName") == "gateway"]
    require(len(expected) == 1, "VM net-node: unexpected gateway name or Site")
    connected = [p for p in expected if (p.get("tunnel") or {}).get("interface")]
    require(connected, "VM net-node: missing tunnel interface for dedicated gateway")
    connected = [p for p in connected if p["tunnel"].get("protocol") == "WireGuard"]
    require(connected, "VM net-node: expected WireGuard for the VM gateway assignment")
    for peer in connected:
        health = peer.get("healthCheck") or {}
        if health.get("enabled") is True and health.get("status", "").lower() == "up":
            return
    raise RuntimeError("VM net-node: dedicated gateway health check is not up")


def healthy(vm, worker_ssh, gateway_ssh, deadline=None):
    try:
        check_health_route(worker_ssh, deadline=deadline)
        check_health_route(gateway_ssh, "PAIR_WORKER_CIDR", deadline=deadline)
        check_vm_network(vm, deadline)
        status = network_status(GW_IP, deadline)
        info = status.get("nodeInfo") or {}
        peers = [p for p in status.get("peers") or [] if p.get("name") in (vm, vm + "/assignment/gw-main")
                 and p.get("siteName") == "default" and (p.get("tunnel") or {}).get("protocol") == "WireGuard"]
        require(info.get("name") == GW_NODE and info.get("siteName") == "gateway"
                and info.get("isGateway") is True and len(peers) == 1, "unexpected gateway or reverse peer")
        health = peers[0].get("healthCheck") or {}
        return (bool(peers[0]["tunnel"].get("interface")) and health.get("enabled") is True
                and health.get("status", "").lower() == "up")
    except (RuntimeError, AttributeError, TypeError):
        # A missing or malformed status is not a healthy sample.
        return False


def health_streak(samples):
    streak = 0
    for ok in samples:
        streak = streak + 1 if ok else 0
    return streak


def wait_healthy(vm, worker_ssh, gateway_ssh):
    start = time.monotonic()
    samples = []
    for tick in range(1, 121):
        deadline = start + tick * 5
        if time.monotonic() >= deadline:
            samples.append(False)
            continue
        ok = healthy(vm, worker_ssh, gateway_ssh, deadline)
        samples.append(ok and time.monotonic() <= deadline)
        if health_streak(samples) >= 3:
            return
        time.sleep(max(0, deadline - time.monotonic()))
    raise RuntimeError("bidirectional overlay health did not stabilize in ten minutes")


def probe(phase, remote_ip, service_ip):
    # Kubelet runs this locally; the API server need not stream exec to the VM.
    return ["sh", "-c", """
rc=0
if ! answer=$(nslookup -type=A kubernetes.default.svc.cluster.local. 2>/dev/null); then
    echo DNS_LOOKUP_FAILED
    rc=11
elif ! printf '%s\\n' "$answer" | awk -v ip="$1" '$NF == ip { found=1 } END { exit !found }'; then
    echo DNS_WRONG_ADDRESS
    rc=11
fi
if ! body=$(wget -T 5 -qO- "http://$2:8080/") || [ "$body" != "$3" ]; then
    echo HTTP_FAILED
    rc=12
fi
exit "$rc"
""", "probe", service_ip, remote_ip, phase]


def workloads(phase, vm, *, recheck=False):
    # Fresh Pods per phase ensure both nodes can still set up Pod networking.
    if recheck:
        server = get("pod/server-" + phase, "-n", "default")
        require(ready(server) and server["spec"]["nodeName"] == CONTROL and not server["spec"].get("hostNetwork")
                and ip_address(server["status"]["podIP"]) in ip_network(CONTROL_POOL),
                "invalid server at final probe")
        remote_ip = server["status"]["podIP"]
    for role, node, command in (
        ("server", CONTROL, ["sh", "-ec", f"mkdir /www; echo {phase} > /www/index.html; exec httpd -f -p 8080 -h /www"]),
        ("client", vm, ["sleep", "600"]),
    ):
        if recheck and role == "server":
            continue
        name = role + "-" + phase + ("-final" if recheck else "")
        pod = {"apiVersion": "v1", "kind": "Pod", "metadata": {"name": name, "namespace": "default"},
               "spec": {"nodeName": node, "hostNetwork": False, "restartPolicy": "Never",
                        "automountServiceAccountToken": False,
                        "containers": [{"name": role, "image": "busybox:1.36.1", "command": command}]}}
        if role == "client":
            service_ip = get("service/kubernetes", "-n", "default")["spec"]["clusterIP"]
            pod["spec"]["containers"][0]["readinessProbe"] = {
                "exec": {"command": probe(phase, remote_ip, service_ip)},
                "periodSeconds": 5, "timeoutSeconds": 15}
        kubectl("create", "-f", "-", stdin=json.dumps(pod))
        try:
            kubectl("wait", "-n", "default", "--for=condition=Ready", "pod/" + name,
                    "--timeout=180s", timeout=190)
        except RuntimeError:
            events = get("events", "-n", "default", "--field-selector", f"involvedObject.name={name}")
            for event in events["items"]:
                for marker in ("DNS_LOOKUP_FAILED", "DNS_WRONG_ADDRESS", "HTTP_FAILED"):
                    if marker in event.get("message", ""):
                        print(f"{name}: {marker}", flush=True)
            raise
        live = get("pod/" + name, "-n", "default")
        pool = CONTROL_POOL if role == "server" else os.environ["PAIR_WORKER_CIDR"]
        require(live["spec"]["nodeName"] == node and not live["spec"].get("hostNetwork")
                and ready(live) and ip_address(live["status"]["podIP"]) in ip_network(pool),
                f"invalid {role} placement, Pod IP or readiness")
        if role == "server":
            remote_ip = live["status"]["podIP"]


def install(cli, config):
    nodes = {n["metadata"]["name"]: n for n in get("nodes")["items"]}
    require(set(nodes) == {CONTROL, KIND_WORKER}, "expected fresh two-node kind cluster")
    check_node(nodes[CONTROL], "cluster", CONTROL_IP, CONTROL_POOL)
    check_node(nodes[KIND_WORKER], "cluster", KIND_IP, KIND_POOL)
    # Restrict kindnet before VM registration so it never writes a CNI config there.
    kubectl("label", "nodes", CONTROL, KIND_WORKER, "pair-kindnet=true", "--overwrite")
    kubectl("patch", "daemonset/kindnet", "-n", "kube-system", "--type=merge", "-p",
            json.dumps({"spec": {"template": {"spec": {"nodeSelector": {"pair-kindnet": "true"}}}}}))
    kubectl("rollout", "status", "daemonset/kindnet", "-n", "kube-system", "--timeout=120s", timeout=130)
    run(cli, "install", "--kubeconfig", config, timeout=600)
    # The two kind nodes share a Site, separate from the VM on the same bridge.
    run(cli, "site", "init", "--kubeconfig", config, "--name", "default",
        "--cluster-node-cidr", "192.168.100.0/29", "--node-cidr", VM_IP + "/32",
        "--cluster-pod-cidr", "10.244.0.0/23", "--pod-cidr", INITIAL_WORKER_POOL,
        "--manage-cni-plugin=false", timeout=180)
    # Both guests use Unbounded CNI; Kubernetes allocates all four Pod CIDRs.
    kubectl("patch", "sites.unbounded-cloud.io/default", "--type=json", "-p", json.dumps([
        {"op": "add", "path": "/spec/podCidrAssignments/0/assignmentEnabled", "value": False},
        {"op": "replace", "path": "/spec/manageCniPlugin", "value": True},
    ]))
    kubectl("create", "-f", "-", stdin=json.dumps({
        "apiVersion": "unbounded-cloud.io/v1alpha3", "kind": "Site",
        "metadata": {"name": "gateway", "labels": {"unbounded-cloud.io/site": "gateway"}},
        "spec": {"nodeCidrs": [GW_IP + "/32"], "manageCniPlugin": True,
                 "podCidrAssignments": [{"assignmentEnabled": False, "cidrBlocks": [INITIAL_GATEWAY_POOL]}]},
    }))
    # All Sites are on-link. Keep their node addresses out of the overlay
    # without creating a direct Pod mesh that bypasses the gateway.
    kubectl("create", "-f", "-", stdin=json.dumps({
        "apiVersion": "net.unbounded-cloud.io/v1alpha1", "kind": "SitePeering",
        "metadata": {"name": "vm-bridge"},
        "spec": {"sites": ["cluster", "default", "gateway"], "meshNodes": False},
    }))
    # The kind nodes share the gateway's bridge but cannot terminate overlay
    # tunnels without neighbor sysctls. Keep the worker leg on WireGuard.
    for site, protocol in (("cluster", "None"), ("default", "WireGuard")):
        kubectl("patch", f"sitegatewaypoolassignments.net.unbounded-cloud.io/{site}", "--type=merge",
                "-p", json.dumps({"spec": {"tunnelProtocol": protocol}}))
    # The CLI creates an External pool, but kind has no routable public gateway.
    kubectl("patch", "gatewaypools.net.unbounded-cloud.io/gw-main", "--type=merge",
            "-p", json.dumps({"spec": {"type": "Internal"}}))
    sites()
    wait(lambda: get("clusterrolebinding/unbounded-bootstrapper-node-autoapprove"))
    wait(lambda: get("deployment/machina-controller", "-n", SYSTEM))
    kubectl("rollout", "status", "-n", SYSTEM, "deployment/machina-controller",
            "--timeout=300s", timeout=310)


def checkpoint_inventory(root, releases, tag):
    workloads, resources = release_inventory(root / tag, releases[tag])
    source = os.environ["PAIR_SOURCE"]
    if tag != source:
        # These defaults are create-only. Machina also reconciles the API
        # endpoint, which check_config verifies along with current rollout hashes.
        _, original = release_inventory(root / source, releases[source])
        for name in ("unbounded-net-config", "gantry-config", "machina-config"):
            resources["ConfigMap", name] = original["ConfigMap", name]
    return workloads, resources


def qualify(phase: str) -> dict:
    import guest_upgrade as guest

    start = time.monotonic()
    root = Path(os.environ["RUNNER_TEMP"]) / "verified"
    plan = json.loads((root / "plan.json").read_text())
    tag, worker_tag, gateway_tag = versions(phase)
    releases = plan["releases"]
    expected = checkpoint_inventory(root, releases, tag)
    remote = {role: guest.ssh(role) for role in ("worker", "gateway")}

    def observe():
        current, vm, components = snapshot(expected)
        agents = {role: guest.active(remote[role], version, releases[version]["assets"][AGENT])
                  for role, version in (("worker", worker_tag), ("gateway", gateway_tag))}
        return current, vm, components, agents

    current, vm, _, _ = wait(observe, seconds=600)
    workloads(phase, vm)
    wait_healthy(vm, remote["worker"], remote["gateway"])
    after, _, components, agents = observe()
    check_identity(current, after)
    # A previous Ready condition can predate a long overlay recovery.
    workloads(phase, vm, recheck=True)
    return {"phase": phase, "identity": current, "components": components, "agents": agents,
            "seconds": round(time.monotonic() - start, 3)}


def main():
    from guest_upgrade import upgrade_guest

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=["install", *PHASES])
    phase = parser.parse_args().phase
    root = Path(os.environ["RUNNER_TEMP"])
    staged = root / "verified"
    source, target = os.environ["PAIR_SOURCE"], os.environ["PAIR_TARGET"]
    config = os.environ["KUBECONFIG"]
    require(config and os.pathsep not in config and kubectl("config", "current-context") == "kind-operator-pair",
            "expected dedicated kind-operator-pair kubeconfig")
    version = json.loads(kubectl("version", "-o", "json"))["serverVersion"]["gitVersion"]
    require(version == os.environ["PAIR_KUBERNETES"], "unexpected Kubernetes patch")
    check_digest(staged / "plan.json", "sha256:" + os.environ["PLAN_DIGEST"])
    plan = json.loads((staged / "plan.json").read_text())
    rows = [row for row in plan["include"] if row["source"] == source and row["target"] == target
            and row["kubernetes"] == version and row["platform"] == "linux-amd64"]
    require(len(rows) == 1, "pair not in verified plan")
    state = root / "operator-pair.json"
    if phase == "install":
        install(staged / source / "kubectl-unbounded", config)
        return
    if phase == "source":
        require(not state.exists(), "unexpected prior checkpoint")
        result = {"schema_version": 1, **rows[0], "plan_digest": os.environ["PLAN_DIGEST"],
                  "sha": plan["releases"][target]["sha"], "job_url": os.environ["PAIR_JOB_URL"],
                  "checkpoints": []}
    else:
        result = json.loads(state.read_text())
        require(result["plan_digest"] == os.environ["PLAN_DIGEST"] and result["source"] == source
                and result["kubernetes"] == version and result["job_url"] == os.environ["PAIR_JOB_URL"]
                and [c["phase"] for c in result["checkpoints"]] == list(PHASES[:PHASES.index(phase)]),
                "unexpected checkpoint sequence")
    if phase == "managed":
        run(staged / target / "kubectl-unbounded", "install", "--kubeconfig", config,
            "--timeout=600s", timeout=630)
    elif phase in ("worker", "complete"):
        binary = staged / target / AGENT
        check_digest(binary, plan["releases"][target]["assets"][AGENT])
        upgrade_guest("worker" if phase == "worker" else "gateway", binary)
    checkpoint = qualify(phase)
    if result["checkpoints"]:
        check_identity(result["checkpoints"][0]["identity"], checkpoint["identity"])
    result["checkpoints"].append(checkpoint)
    state.write_text(json.dumps(result, sort_keys=True, indent=2) + "\n")
    print(f"{phase} qualified on Kubernetes {version}")


if __name__ == "__main__":
    try:
        main()
    except RuntimeError as exc:
        raise SystemExit(str(exc)) from None
