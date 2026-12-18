# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""Unit tests for centerpivot_e2e.py and nebraska.py, which run without a VM, a cluster, or Podman:

    python3 -m unittest discover -s hack/acl-abupdate -p 'test_centerpivot_e2e.py'
"""

from __future__ import annotations

import argparse
import base64
import contextlib
import datetime
import fcntl
import json
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import unittest
import unittest.mock
from collections.abc import Callable
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import centerpivot_e2e as e2e  # noqa: E402
import nebraska  # noqa: E402
from errors import StepError  # noqa: E402

SHA384 = "84fd62b2b2c80d267d86ee0d7e9c38b1f9f24d1aea2bc9ccb1abbe4cafeec0cfd4fb371e2a306da9e9c62657089897f3"


def data_url(text: str) -> str:
    return "data:;base64," + base64.b64encode(text.encode()).decode()


def ignition(api_server: str = "https://127.0.0.1:40123") -> dict:
    """The parts of kubectl-unbounded's Ignition config the harness reads."""
    config = {"MachineName": "acl-e2e-1", "Kubelet": {"ApiServer": api_server, "BootstrapToken": "abcdef.0123456789abcdef"}}
    return {
        "ignition": {"version": "3.4.0"},
        "storage": {"files": [
            {"path": "/opt/unbounded/agent/bin/unbounded-agent", "mode": 0o755,
             "contents": {"source": "https://unbounded.invalid/unbounded-agent", "verification": {"hash": "sha256-aa"}}},
            {"path": "/etc/unbounded/agent/config.json", "mode": 0o600, "contents": {"source": data_url(json.dumps(config))}},
        ]},
        "systemd": {"units": [{"name": "unbounded-agent-bootstrap.service", "enabled": True,
                               "contents": "[Service]\nType=oneshot\n"}]},
    }


def machine(state: dict | None) -> dict:
    annotations = {e2e.STATE_ANNOTATION: json.dumps(state)} if state else {}
    return {"metadata": {"name": "acl-e2e-1", "annotations": annotations}}


def node(name: str = "acl-e2e-1", *, ready: bool = True, tainted: bool = False, version: str = "3.0.1") -> dict:
    return {
        "metadata": {"name": name, "uid": f"uid-{name}", "annotations": {
            e2e.AGENT_INFO: json.dumps({"schemaVersion": "1", "machineId": f"id-{name}", "currentVersion": version})}},
        "spec": {"taints": [{"key": e2e.UPDATING_TAINT, "effect": "NoSchedule"}] if tainted else []},
        "status": {"conditions": [{"type": "Ready", "status": "True" if ready else "False"}]},
    }


class SiteTest(unittest.TestCase):
    def test_settings_fit_the_crd_budget(self) -> None:
        self.assertEqual(e2e.budget_problem(e2e.SETTINGS), "")
        defaults = {"updateTimeout": "2h", "statusDeadline": "5m", "drainDeadline": "30m", "restartDeadline": "30m"}
        self.assertEqual(e2e.budget_problem(defaults), "")
        # The defaults need 110m: 40m, two status deadlines, the drain, and the restart.
        self.assertEqual(e2e.budget_problem({**defaults, "updateTimeout": "110m"}), "")
        self.assertIn("shorter than the 111m", e2e.budget_problem({**defaults, "updateTimeout": "110m",
                                                                   "statusDeadline": "5m30s"}))

    def test_rebuild_settings_fit(self) -> None:
        self.assertEqual(e2e.budget_problem({**e2e.SETTINGS, **e2e.REBUILD_SETTINGS}), "")
        self.assertLessEqual(e2e.parse_duration(e2e.REBUILD_SETTINGS["updateTimeout"]),
                             e2e.GROUP_UPDATE_TIMEOUT_MINUTES * 60, "Nebraska's group timeout covers it")
        self.assertGreaterEqual(e2e.parse_duration(e2e.REBUILD_SETTINGS["restartDeadline"]), e2e.REBUILD_SECONDS,
                                "a repave fits in the restart deadline")

    def test_durations(self) -> None:
        for text, seconds in {"65m": 3900, "1h5m": 3900, "30s": 30, "2h": 7200, "5m30s": 330}.items():
            self.assertEqual(e2e.parse_duration(text), seconds, text)
        for text in ("", "5", "1d", "m5"):
            with self.subTest(text=text), self.assertRaises(StepError):
                e2e.parse_duration(text)

    def test_allowed_sources(self) -> None:
        # The CEL list is JSON too: a pair of fragments per app, as the request's compact JSON has them.
        server = "https://192.168.114.1:8443/v1/update"
        pairs = json.loads(e2e.allowed_sources(server, ["app-1", "app-2"]))
        self.assertEqual(pairs, [[f'"server":"{server}"', '"appId":"app-1"'], [f'"server":"{server}"', '"appId":"app-2"']])
        request = json.dumps({"server": server, "appId": "app-2", "track": "e2e"}, separators=(",", ":"))
        self.assertTrue(any(a in request and b in request for a, b in pairs))
        self.assertEqual(e2e.allowed_sources(server, []), "[]")

    def test_site(self) -> None:
        site = e2e.site_manifest(e2e.cluster.ClusterSpec(user="tester"), {"enabled": True})
        self.assertEqual(site["spec"]["nodeCidrs"], ["192.168.114.0/24"])
        self.assertEqual(site["spec"]["components"]["centerPivot"], {"enabled": True})
        center_pivot = e2e.center_pivot("https://n/v1/update", "app-1", e2e.SETTINGS)
        self.assertEqual(center_pivot["apps"], [{"name": "acl", "appID": "app-1", "defaultTrack": "e2e"}])
        self.assertEqual(center_pivot["caConfigMap"], e2e.CA_CONFIGMAP)
        self.assertEqual(center_pivot["drainDeadline"], "4m")
        # The operator would install these for the Site, and up builds neither image.
        self.assertEqual(site["spec"]["components"]["gantry"], {"enabled": False})
        self.assertEqual(site["spec"]["components"]["tokenRefresher"], {"enabled": False})

    def test_paused_policy(self) -> None:
        env = e2e.E2E(e2e.cluster.ClusterSpec(user="tester"), {"install": e2e.INSTALL_OPERATOR})
        paused = env.paused_policy()
        self.assertNotIn("enabled", paused)
        self.assertEqual(paused["maxUnavailable"], 0, "no node gets a slot")
        self.assertEqual(paused["apps"][0]["appID"], e2e.PAUSED_APP_ID)
        self.assertEqual(paused["nebraskaURL"], f"https://192.168.114.1:{e2e.FRONT_PORT}/v1/update")
        self.assertEqual(e2e.budget_problem(paused), "")

    def test_install_mode(self) -> None:
        spec = e2e.cluster.ClusterSpec(user="tester")
        self.assertTrue(e2e.E2E(spec, {"install": e2e.INSTALL_OPERATOR}).operator)
        self.assertFalse(e2e.E2E(spec, {"install": e2e.INSTALL_DIRECT}).operator)
        self.assertFalse(e2e.E2E(spec, {}).operator, "an environment from before the operator install had its manifests")

    def test_allows_source(self) -> None:
        server = "https://192.168.114.1:8443/v1/update"

        def policy(expression: str) -> dict:
            return {"spec": {"variables": [{"name": "allowedSources", "expression": expression}]}}

        # As the operator renders it, for every app of every Site that enables centerpivot.
        rendered = policy(e2e.allowed_sources(server, ["app-1", "app-2"]))
        self.assertTrue(e2e.allows_source(rendered, server, "app-2"))
        self.assertFalse(e2e.allows_source(rendered, server, "app-3"))
        self.assertFalse(e2e.allows_source(rendered, "https://other/v1/update", "app-1"), "another Nebraska")
        self.assertFalse(e2e.allows_source(policy("[]"), server, "app-1"))
        self.assertFalse(e2e.allows_source(None, server, "app-1"), "the policy isn't there yet")

    def test_site_condition(self) -> None:
        site = {"status": {"conditions": [{"type": "MachinaReady", "status": "True"},
                                          {"type": "CenterPivotReady", "status": "False", "reason": "UpdatesHeld"}]}}
        self.assertEqual(e2e.cluster.condition(site, "CenterPivotReady")["reason"], "UpdatesHeld")
        self.assertEqual(e2e.cluster.condition(site, "GantryReady"), {})
        self.assertEqual(e2e.cluster.condition({}, "CenterPivotReady"), {})
        self.assertEqual(e2e.cluster.condition(None, "CenterPivotReady"), {})

    def test_component_overrides(self) -> None:
        config_map = e2e.component_overrides()
        self.assertEqual(config_map["metadata"], {"name": "unbounded-component-overrides", "namespace": e2e.NAMESPACE})
        document = json.loads(config_map["data"]["e2e.yaml"])
        self.assertEqual(document["apiVersion"], "overrides.unbounded-cloud.io/v1alpha1")
        entries = {(o["component"], o["kind"], o["name"]): o["patch"] for o in document["overrides"]}
        # The images up builds are loaded into the nodes, not pulled.
        for component, kind, name, container in (("machina", "Deployment", "machina-controller", "machina-controller"),
                                                  ("centerpivot", "Deployment", "centerpivot", "centerpivot"),
                                                  ("centerpivot", "DaemonSet", "centerpivot-node-info", "node-info")):
            self.assertEqual(entries[(component, kind, name)]["spec"]["template"]["spec"]["containers"],
                             [{"name": container, "imagePullPolicy": "IfNotPresent"}], name)
        # net runs nowhere.
        self.assertEqual(entries[("net", "Deployment", "unbounded-net-controller")], {"spec": {"replicas": 0}})
        self.assertEqual(entries[("net", "DaemonSet", "unbounded-net-node")]["spec"]["template"]["spec"]["nodeSelector"],
                         {e2e.NO_NET_LABEL: "run"})
        self.assertEqual(len(entries), 5)

    def test_helm_pin(self) -> None:
        # The pin the Makefile's install-helm downloads, read from the Makefile itself.
        version, sha = e2e.helm_pin((e2e.REPO / "Makefile").read_text())
        self.assertRegex(version, r"^\d+\.\d+\.\d+$")
        self.assertRegex(sha, r"^[0-9a-f]{64}$")
        makefile = ("HELM_VERSION ?= 3.1.2\nifeq ($(HELM_OS)-$(HELM_ARCH),linux-arm64)\n\tHELM_SHA256 := " + "b" * 64 +
                    "\nelse ifeq ($(HELM_OS)-$(HELM_ARCH),linux-amd64)\n\tHELM_SHA256 := " + "a" * 64 + "\nendif\n")
        self.assertEqual(e2e.helm_pin(makefile), ("3.1.2", "a" * 64))
        with self.assertRaises(StepError):
            e2e.helm_pin("HELM_VERSION ?= 3.1.2\n")

    def test_bootstrap_token(self) -> None:
        secret = e2e.bootstrap_token_secret("abcdef", "0123456789abcdef", "2026-12-01T00:00:00Z")
        self.assertEqual(secret["metadata"]["labels"], {"unbounded-cloud.io/site": "e2e"})
        self.assertEqual(base64.b64decode(secret["data"]["auth-extra-groups"]).decode(), e2e.BOOTSTRAP_GROUP)

    def test_workload(self) -> None:
        namespace, deployment, budget = e2e.workload_manifests(2)
        self.assertEqual(namespace["metadata"]["name"], e2e.WORKLOAD_NAMESPACE)
        self.assertEqual(deployment["spec"]["replicas"], 2)
        terms = deployment["spec"]["template"]["spec"]["affinity"]["nodeAffinity"][
            "requiredDuringSchedulingIgnoredDuringExecution"]["nodeSelectorTerms"]
        self.assertEqual(terms[0]["matchExpressions"][0]["key"], e2e.MANAGED_LABEL)
        spread, = deployment["spec"]["template"]["spec"]["topologySpreadConstraints"]
        self.assertEqual(spread["labelSelector"], deployment["spec"]["selector"])
        self.assertEqual((spread["whenUnsatisfiable"], spread["maxSkew"], spread["nodeTaintsPolicy"]),
                         ("DoNotSchedule", 1, "Honor"))
        self.assertEqual(budget["spec"], {"minAvailable": 1, "selector": deployment["spec"]["selector"]})


class MachineTest(unittest.TestCase):
    def test_machine_configuration(self) -> None:
        labels = {e2e.MANAGED_LABEL: "true", "unbounded-cloud.io/site": "e2e"}
        configuration = e2e.machine_configuration(labels)
        self.assertEqual(configuration["metadata"]["name"], e2e.MACHINE_CONFIG)
        self.assertEqual(configuration["spec"]["updateStrategy"], {"type": "OnDelete"})
        self.assertEqual(configuration["spec"]["template"], {"kubernetes": {"nodeLabels": labels}},
                         "only the labels, so a new version changes nothing else")
        labels["other"] = "x"
        self.assertNotIn("other", configuration["spec"]["template"]["kubernetes"]["nodeLabels"])

    def test_configuration_version(self) -> None:
        base = {e2e.MANAGED_LABEL: "true"}
        rebuilt = {**base, e2e.CONFIG_VERSION_LABEL: "rebuilt"}

        def version(number: int, labels: dict | None) -> dict:
            kubernetes = {"nodeLabels": labels} if labels is not None else {}
            return {"spec": {"version": number, "template": {"kubernetes": kubernetes}}}

        versions = {"items": [version(1, base), version(2, rebuilt), version(3, base), version(4, None)]}
        self.assertEqual(e2e.configuration_version(versions, base), 3)
        self.assertEqual(e2e.configuration_version(versions, rebuilt), 2)
        self.assertEqual(e2e.configuration_version(versions, {"other": "x"}), 0)
        self.assertEqual(e2e.configuration_version({}, base), 0)

    def test_machine_operation(self) -> None:
        held = e2e.machine_operation("held", "acl-e2e-1", "NodeReboot", suspend=True)
        self.assertEqual(held["spec"], {"machineRef": "acl-e2e-1", "operationKind": "NodeReboot", "suspend": True})
        self.assertEqual(held["metadata"]["labels"], {e2e.E2E_LABEL: "true"}, "reset removes what's labeled")
        unfinished = e2e.machine_operation("unfinished", "acl-e2e-2", "HostPowerOn")
        self.assertNotIn("suspend", unfinished["spec"])


class IgnitionTest(unittest.TestCase):
    def test_payload(self) -> None:
        payload = e2e.ignition_payload(ignition(), "https://127.0.0.1:40123", "https://192.168.114.2:6443")
        self.assertEqual(payload["binary"], "/opt/unbounded/agent/bin/unbounded-agent")
        self.assertEqual(json.loads(payload["config"])["Kubelet"]["ApiServer"], "https://192.168.114.2:6443")
        self.assertIs(json.loads(payload["config"])["Gantry"]["Disabled"], True)
        self.assertEqual((payload["config_path"], payload["config_mode"]), ("/etc/unbounded/agent/config.json", 0o600))
        self.assertEqual(payload["unit"], "unbounded-agent-bootstrap.service")

    def test_site_without_gantry_overrides_the_agent_default(self) -> None:
        doc = ignition()
        contents = doc["storage"]["files"][1]["contents"]
        config = json.loads(base64.b64decode(contents["source"].split(",")[1]))
        config["Gantry"] = {"Disabled": False}
        contents["source"] = data_url(json.dumps(config))
        payload = e2e.ignition_payload(doc, config["Kubelet"]["ApiServer"], "https://192.168.114.2:6443")
        self.assertIs(json.loads(payload["config"])["Gantry"]["Disabled"], True)

    def test_payload_needs_the_loopback_server(self) -> None:
        with self.assertRaises(StepError):
            e2e.ignition_payload(ignition("https://10.0.0.1:6443"), "https://127.0.0.1:40123", "https://192.168.114.2:6443")

    def test_payload_needs_its_parts(self) -> None:
        doc = ignition()
        doc["storage"]["files"] = doc["storage"]["files"][1:]
        with self.assertRaises(StepError):
            e2e.ignition_payload(doc, "https://127.0.0.1:40123", "https://192.168.114.2:6443")
        doc = ignition()
        doc["systemd"]["units"] = []
        with self.assertRaises(StepError):
            e2e.ignition_payload(doc, "https://127.0.0.1:40123", "https://192.168.114.2:6443")


class SampleTest(unittest.TestCase):
    def test_external_protocol_keeps_identity_and_detects_default_writes(self) -> None:
        worker = node()
        worker["metadata"]["annotations"].update({e2e.REQUEST_ANNOTATION: "wrong",
                                                 f"{e2e.EXTERNAL_PREFIX}/update-request": '{"operation":"stage"}'})
        name = worker["metadata"]["name"]
        sample = e2e.sample_of([name], {"items": [worker]}, {}, None, trident_prefix=e2e.EXTERNAL_PREFIX)
        self.assertEqual(e2e.operations_seen([sample], name), {"stage"})
        self.assertEqual(sample["nodes"][name]["defaultProtocolKeys"], ["update-request"])
        self.assertEqual(sample["nodes"][name]["version"], "3.0.1")

    def test_node_view(self) -> None:
        state = {"phase": "Draining", "reason": "1 pods left to move", "attempts": 1, "grant": {"version": "3.0.2"},
                 "targetVersion": "3.0.2"}
        view = e2e.node_view(node(tainted=True), machine(state))
        self.assertEqual((view["phase"], view["attempts"], view["grant"], view["endGrant"]), ("Draining", 1, True, False))
        self.assertFalse(view["confirm"])
        self.assertEqual(view["targetVersion"], "3.0.2")
        self.assertTrue(view["tainted"] and view["ready"])
        self.assertEqual((view["version"], view["machineId"]), ("3.0.1", "id-acl-e2e-1"))
        self.assertEqual(view["workloads"], 0)
        held = e2e.node_view(node(tainted=True), machine({"phase": "Held", "workloads": [{"kind": "Deployment"}]}))
        self.assertEqual(held["workloads"], 1, "held, it keeps its slot until they recover")
        idle = e2e.node_view(None, machine(None))
        self.assertEqual((idle["phase"], idle["exists"], idle["ready"], idle["version"]), ("Idle", False, False, ""))
        # Shown as clearing a hold sees it: a grant written at all is one.
        empty = e2e.node_view(None, machine({"phase": "Held", "endGrant": {}}))
        self.assertTrue(empty["endGrant"])
        self.assertFalse(e2e.settled_hold(empty))
        self.assertEqual(e2e.state_of({"metadata": {"annotations": {e2e.STATE_ANNOTATION: "{"}}})["phase"], "Unreadable")
        self.assertEqual(view["protections"], [])

    def test_protections_on(self) -> None:
        self.assertEqual(e2e.protections_on(None), [])
        both = {"karpenter.sh/do-not-disrupt": "true", f"{e2e.PREFIX}/do-not-disrupt": "true",
                "cluster-autoscaler.kubernetes.io/scale-down-disabled": "true", f"{e2e.PREFIX}/scale-down-disabled": "true",
                "other": "x"}
        self.assertEqual(e2e.protections_on({"metadata": {"annotations": both}}), e2e.ALL_PROTECTIONS)
        # Something else's, without centerpivot's marker.
        self.assertEqual(e2e.protections_on({"metadata": {"annotations": {"karpenter.sh/do-not-disrupt": "true"}}}),
                         ["karpenter.sh/do-not-disrupt"])
        # The autoscalers honor only "true".
        self.assertEqual(e2e.protections_on({"metadata": {"annotations": {**both, "karpenter.sh/do-not-disrupt": "false"}}}),
                         [key for key in e2e.ALL_PROTECTIONS if key != "karpenter.sh/do-not-disrupt"])

    def test_unprotected(self) -> None:
        self.assertTrue(e2e.unprotected({"metadata": {"annotations": {"other": "x"}}}))
        self.assertFalse(e2e.unprotected(None), "a Node that's gone proves nothing")
        self.assertFalse(e2e.unprotected({"metadata": {"annotations": {f"{e2e.PREFIX}/scale-down-disabled": "false"}}}),
                         "any value")

    def test_updated(self) -> None:
        def view(phase: str, version: str, reason: str = "") -> dict:
            state = {"phase": phase, "targetVersion": "3.0.2", "reason": reason}
            return e2e.node_view(node(version=version), machine(state))

        self.assertTrue(e2e.updated(view("Idle", "3.0.2", "updated to 3.0.2"), "3.0.2"))
        # The next check writes its own reason, and the node stays updated.
        self.assertTrue(e2e.updated(view("Idle", "3.0.2"), "3.0.2"))
        self.assertFalse(e2e.updated({**view("Idle", "3.0.2"), "ready": False}, "3.0.2"))
        self.assertFalse(e2e.updated(view("Recovering", "3.0.2"), "3.0.2"))
        self.assertFalse(e2e.updated(view("Idle", "3.0.1", "staging 3.0.2 failed"), "3.0.2"))
        self.assertFalse(e2e.updated(view("Held", "3.0.1"), "3.0.2"))

    def test_samples(self) -> None:
        def sample(a: str, b: str) -> dict:
            machines = {"items": [{"metadata": {"name": "acl-e2e-1", "annotations": {e2e.STATE_ANNOTATION: json.dumps({"phase": a})}}},
                                  {"metadata": {"name": "acl-e2e-2", "annotations": {e2e.STATE_ANNOTATION: json.dumps({"phase": b})}}}]}
            return e2e.sample_of(["acl-e2e-1", "acl-e2e-2"], {"items": [node("acl-e2e-1"), node("acl-e2e-2")]}, machines,
                                 {"status": {"availableReplicas": 2}})

        samples = [sample("Idle", "Idle"), sample("Staging", "Idle"), sample("Staging", "Idle"), sample("Idle", "Checking")]
        self.assertEqual(samples[0]["available"], 2)
        self.assertEqual(e2e.most_updating(samples), 1)
        self.assertEqual(e2e.most_updating([*samples, sample("Recovering", "Staging")]), 2)
        self.assertEqual(e2e.phases_seen(samples, "acl-e2e-1"), ["Idle", "Staging", "Idle"])
        self.assertEqual(e2e.most_updating([]), 0)

    def test_unavailable_is_not_just_updating(self) -> None:
        name = "acl-e2e-1"

        def sampled(n: dict | None, state: dict, *ops: dict) -> dict:
            return e2e.sample_of([name], {"items": [n] if n else []}, {"items": [machine(state)]}, None,
                                 {"items": ops})["nodes"][name]

        idle = {"phase": "Idle"}
        held = {"phase": "Held"}
        busy = e2e.machine_operation("op", name, "HostPowerOn")
        for view in [sampled(None, idle), sampled(node(ready=False), idle),
                     sampled({**node(), "spec": {"unschedulable": True}}, idle),
                     sampled(node(), idle, busy), sampled(node(tainted=True), held),
                     sampled(node(), {**held, "keepTaint": True}),
                     sampled(node(), {**held, "workloads": [{}]}), sampled(node(), {**idle, "workloads": [{}]})]:
            with self.subTest(view=view):
                self.assertEqual(e2e.most_updating([{"nodes": {name: view}}]), 0)
                self.assertTrue(e2e.unavailable(view))
        self.assertTrue(e2e.unavailable(sampled(node(), {"phase": "Recovering"})))
        self.assertFalse(e2e.unavailable(sampled(node(), held)), "a settled, untainted hold releases its slot")
        suspended = e2e.machine_operation("held", name, "NodeReboot", suspend=True)
        self.assertFalse(e2e.unavailable(sampled(node(), idle, suspended, {**busy, "status": {"phase": "Complete"}},
                                                {**busy, "status": {"phase": "Failed"}})))

    def test_phase_counts(self) -> None:
        text = "\n".join([
            "# HELP centerpivot_phase_seconds How long nodes spent in each phase of an update.",
            "# TYPE centerpivot_phase_seconds histogram",
            'centerpivot_phase_seconds_bucket{app="acl",next="Draining",phase="Staging",policy="e2e",le="5"} 0',
            'centerpivot_phase_seconds_sum{app="acl",next="Draining",phase="Staging",policy="e2e"} 61.5',
            'centerpivot_phase_seconds_count{app="acl",next="Draining",phase="Staging",policy="e2e"} 2',
            'centerpivot_phase_seconds_count{app="",next="Draining",phase="Staging",policy="e2e"} 1',
            'centerpivot_phase_seconds_count{app="acl",next="Idle",phase="Draining",policy="e2e"} 1',
            'centerpivot_phase_seconds_count{app="acl",next="Draining",phase="Staging",policy="other"} 5',
        ])
        self.assertEqual(e2e.phase_counts(text, "e2e"), {("Staging", "Draining"): 3, ("Draining", "Idle"): 1})
        self.assertEqual(e2e.phase_counts("", "e2e"), {})

    def test_blocked_reasons(self) -> None:
        # As the leader served them during rolling, with a reason that has since cleared.
        text = "\n".join([
            "# TYPE centerpivot_updates_blocked gauge",
            'centerpivot_updates_blocked{reason="unavailable",policy="e2e"} 1',
            'centerpivot_updates_blocked{reason="held",policy="e2e"} 0',
            'centerpivot_updates_blocked{reason="invalid_settings",policy="other"} 1',
        ])
        self.assertEqual(e2e.blocked_reasons(text, "e2e"), {"unavailable"})
        self.assertEqual(e2e.blocked_reasons("", "e2e"), set())

    def test_update_id(self) -> None:
        self.assertEqual(e2e.update_id(json.dumps({"nodeUpdateId": "u-1", "operation": "stage"})), "u-1")
        self.assertEqual(e2e.update_id(""), "")

    def test_later_version(self) -> None:
        self.assertEqual(e2e.later_version("3.20261129.1"), "3.20261129.1001")
        self.assertEqual(e2e.later_version("3.20261129.1-rc.1+build"), "3.20261129.1001")
        with self.assertRaises(StepError):
            e2e.later_version("3.20261129")
        self.assertEqual(e2e.update_id("not json"), "")
        self.assertEqual(e2e.update_id("[]"), "")

    def test_rebuilt_uid(self) -> None:
        def node(labels: dict[str, str], uid: str = "new-uid") -> dict:
            return {"metadata": {"name": "acl-e2e-1", "uid": uid, "labels": labels}}

        self.assertEqual(e2e.rebuilt_uid(node({e2e.CONFIG_VERSION_LABEL: "rebuilt"}), "acl-e2e-1"), "new-uid")
        for name, replaced in {
            "registered with the first configuration": node({}),
            "another node": {"metadata": {"name": "acl-e2e-2", "uid": "other",
                                            "labels": {e2e.CONFIG_VERSION_LABEL: "rebuilt"}}},
            "with another configuration label": node({e2e.CONFIG_VERSION_LABEL: "other"}),
            "without a UID": node({e2e.CONFIG_VERSION_LABEL: "rebuilt"}, uid=""),
            "gone": None,
        }.items():
            with self.subTest(name), self.assertRaisesRegex(StepError, "hasn't registered with its rebuild"):
                e2e.rebuilt_uid(replaced, "acl-e2e-1")

    def test_report_grants(self) -> None:
        machine = "ebb9a2bb9365d34e133f8da0664e7366"

        def request(machine_id: str, event: bool, check: bool) -> str:
            parts = '<event eventtype="3" eventresult="2" previousversion="3.1.0"></event>' if event else ""
            parts += "<updatecheck></updatecheck>" if check else ""
            return (f'<?xml version="1.0" encoding="UTF-8"?><request protocol="3.0"><app appid="app" version="3.2.0" '
                    f'track="stable" machineid="{machine_id}">{parts}</app></request>')

        def response(version: str = "") -> str:
            check = (f'<updatecheck status="ok"><manifest version="{version}"></manifest></updatecheck>' if version
                     else '<updatecheck status="noupdate"></updatecheck>')
            return f'<?xml version="1.0" encoding="UTF-8"?><response protocol="3.0"><app appid="app" status="ok">{check}</app></response>'

        exchanges = [
            # centerpivot's check after the restart: no event.
            {"request": request(machine, event=False, check=True), "response": response("3.3.0")},
            # centerpivot's report of a finished update: no check.
            {"request": request(machine, event=True, check=False), "response": response()},
            # Another node's report.
            {"request": request("other", event=True, check=True), "response": response("3.3.0")},
            # The agent's report, with nothing newer.
            {"request": request(machine, event=True, check=True), "response": response()},
            # The agent's report, granted the next version.
            {"request": request(machine, event=True, check=True), "response": response("3.4.0")},
            {"request": "cut sh", "response": ""},
        ]
        self.assertEqual(e2e.report_grants(exchanges, machine), ["3.4.0"])
        self.assertEqual(e2e.report_grants([], machine), [])

    def test_operations_seen(self) -> None:
        def sample(request: str) -> dict:
            return {"nodes": {"acl-e2e-1": {"request": request}}}

        requests = [sample(""), sample(json.dumps({"operation": "stage"})), sample("{"),
                    sample(json.dumps({"operation": "finalize"})), sample("")]
        self.assertEqual(e2e.operations_seen(requests, "acl-e2e-1"), {"stage", "finalize"})


class ObservationTest(unittest.TestCase):
    def setUp(self) -> None:
        self.env = e2e.E2E(e2e.cluster.ClusterSpec(), {"update": {"version": "3.0.2", "baseVersion": "3.0.1"}})
        self.env.cluster.node = unittest.mock.Mock(side_effect=node)
        self.env.kubectl = unittest.mock.Mock(return_value=subprocess.CompletedProcess([], 0, "", ""))
        self.env.kubectl_json = unittest.mock.Mock(return_value={"items": []})
        self.ctx = e2e.Context(self.env, unittest.mock.Mock(omaha=[]), "rolling", Path("unused"))
        self.a, self.b = self.ctx.a.name, self.ctx.b.name

    def drain(self) -> dict:
        draining = node(self.a, tainted=True)
        draining["metadata"]["annotations"].update(dict.fromkeys(e2e.ALL_PROTECTIONS, "true"))
        return e2e.sample_of([self.a, self.b], {"items": [draining, node(self.b)]},
                             {"items": [machine({"phase": "Draining"})]}, {"status": {"availableReplicas": 1}})

    def test_drain_allows_the_initial_machine_write_but_not_a_protection_lost_mid_drain(self) -> None:
        before = self.drain()
        before["nodes"][self.a].update(tainted=False, protections=[])
        good = self.drain()
        self.assertEqual(e2e.drain_problems([before, good, good], self.a), [])
        for samples in ([], [before], [before, before, good], [good, before, good]):
            self.assertTrue(e2e.drain_problems(samples, self.a))
        for key in e2e.ALL_PROTECTIONS:
            with self.subTest(missing=key):
                gap = self.drain()
                gap["nodes"][self.a]["protections"].remove(key)
                self.assertTrue(e2e.drain_problems([gap, good], self.a))
                self.assertTrue(e2e.drain_problems([good, gap, good], self.a))

    def test_rollout_checks_both_availability_and_slots(self) -> None:
        good = self.drain()
        self.ctx.check_rollout([good], [self.ctx.a])
        self.assertFalse(self.ctx.failed(), self.ctx.results)
        for availability in (None, 0):
            with self.subTest(availability=availability):
                self.ctx.results.clear()
                sample = self.drain()
                sample["available"] = availability
                sample["nodes"][self.b].update(phase="Held", tainted=True)
                self.ctx.check_rollout([good, sample, good], [self.ctx.a])
                self.assertEqual([r["check"] for r in self.ctx.results if not r["ok"]],
                                 ["at most one node was unavailable at a time", "the workload stayed available"])

    def test_protections_span_holds_and_workload_recovery_until_release(self) -> None:
        def sample(phase: str, workloads: int = 0, *, cleared: bool = False) -> dict:
            s = self.drain()
            v = s["nodes"][self.a]
            v.update(phase=phase, workloads=workloads, tainted=False)
            if cleared:
                v["protections"] = []
            return s

        idle = sample("Idle", cleared=True)
        for phase, workloads in (("Finalizing", 1), ("Restarting", 1), ("Held", 0), ("Recovering", 0), ("Idle", 1)):
            with self.subTest(phase=phase):
                good = sample(phase, workloads)
                lost = sample(phase, workloads, cleared=True)
                self.assertTrue(e2e.drain_problems([self.drain(), lost, good, idle], self.a))
                self.assertTrue(e2e.drain_problems([self.drain(), good, lost, lost, idle], self.a))
                for key in e2e.ALL_PROTECTIONS:
                    partial = sample(phase, workloads)
                    partial["nodes"][self.a]["protections"].remove(key)
                    self.assertTrue(e2e.drain_problems([self.drain(), good, partial, idle], self.a))
        # Either read can straddle the release patch. The following Idle sample is settled.
        for edge in (sample("Recovering", cleared=True), sample("Idle")):
            self.assertEqual(e2e.drain_problems([self.drain(), sample("Recovering"), edge, idle], self.a), [])

    def test_missing_slot_needs_a_fresh_blocked_pass_with_the_canary_due(self) -> None:
        self.ctx.update.update(filename="update", size=1, sha384=SHA384)
        self.env.nebraska.create_app = unittest.mock.Mock(return_value=unittest.mock.Mock(id="fresh"))
        self.env.install_policy = unittest.mock.Mock()
        self.env.policy = unittest.mock.Mock()
        self.env.wait_for_source = unittest.mock.Mock()
        fresh = 'centerpivot_nodes{app="acl-fresh",policy="e2e",version="3.0.1"} 1\n'
        blocked = 'centerpivot_updates_blocked{policy="e2e",reason="unavailable"} 1\n'
        canary = node(self.a)
        canary["metadata"]["labels"] = {e2e.MANAGED_LABEL: "true", e2e.CANARY_LABEL: "true"}
        absent = e2e.sample_of([self.a, self.b], {"items": [canary]}, {"items": [machine(None)]}, None)
        checked = machine({"phase": "Idle", "lastCheck": "2026-12-15T18:00:00Z"})
        not_due = e2e.sample_of([self.a, self.b], {"items": [canary]}, {"items": [checked]}, None)
        canary["metadata"]["labels"][e2e.PAUSED_LABEL] = "true"
        paused = e2e.sample_of([self.a, self.b], {"items": [canary]}, {"items": [machine(None)]}, None)
        returned = e2e.sample_of([self.a, self.b], {"items": [node(self.a), node(self.b)]}, {}, None)
        for what, sample, metrics, during, ok in [
            ("blocked", absent, [fresh + blocked], None, True),
            ("only absent before enable", returned, [fresh + blocked], None, False),
            ("paused Site", absent, [fresh.replace("acl-fresh", "acl") + blocked], None, False),
            ("different pods", absent, [fresh, blocked], None, False),
            ("recently checked", not_due, [fresh + blocked], None, False),
            ("paused canary", paused, [fresh + blocked], None, False),
            ("returned during scrape", absent, [fresh + blocked], node(self.b), False),
        ]:
            with self.subTest(what), unittest.mock.patch.object(e2e.time, "monotonic", return_value=10), \
                    unittest.mock.patch.object(e2e.time, "sleep"):
                self.env.cluster.node = unittest.mock.Mock(return_value=during)
                self.env.metrics = unittest.mock.Mock(return_value=metrics)
                samples = [dict(absent, started=9), dict(sample, started=11), dict(returned, started=16)]
                self.ctx.monitor = unittest.mock.Mock()
                self.ctx.monitor.latest.side_effect = samples
                self.ctx.monitor.all.return_value = samples
                self.ctx.enable(observe_rebuild=True, **e2e.REBUILD_SETTINGS)
                self.assertEqual(self.ctx.results[-1]["ok"], ok)
        enabled = self.env.install_policy.call_args.args[0]
        self.assertEqual(enabled["maxUnavailable"], 1)
        self.assertEqual(enabled["apps"][0]["name"], "acl-fresh")
        self.env.wait_for_source.assert_not_called()
        self.env.install_policy.assert_called_with(enabled, operations=True)

    def test_rebuild_observes_the_missing_node_while_admission_is_pending(self) -> None:
        self.env.record["install"] = e2e.INSTALL_OPERATOR
        self.ctx.update.update(filename="update", size=1, sha384=SHA384)
        self.env.nebraska.create_app = unittest.mock.Mock(return_value=unittest.mock.Mock(id="fresh"))
        canary = node(self.a)
        canary["metadata"]["labels"] = {e2e.MANAGED_LABEL: "true", e2e.CANARY_LABEL: "true"}
        absent = e2e.sample_of([self.a, self.b], {"items": [canary]}, {"items": [machine(None)]}, None)
        returned = e2e.sample_of([self.a, self.b], {"items": [canary, node(self.b)]}, {}, None)
        samples = [dict(absent, started=9), dict(absent, started=11), dict(returned, started=16)]
        timeline = iter(samples)
        waiting, registered = threading.Event(), threading.Event()

        def admission(server: str, app: str) -> None:
            waiting.set()
            self.assertTrue(registered.wait(5), "the Node should return before admission finishes")

        def scrape() -> list[str]:
            self.assertTrue(waiting.wait(5))
            self.assertFalse(registered.is_set())
            return ['centerpivot_nodes{app="acl-fresh",policy="e2e",version="3.0.1"} 1\n'
                    'centerpivot_updates_blocked{policy="e2e",reason="unavailable"} 1\n']

        def latest() -> dict:
            sample = next(timeline)
            if sample["nodes"][self.b]["exists"]:
                registered.set()
            return sample

        self.ctx.monitor = unittest.mock.Mock()
        self.ctx.monitor.latest.side_effect = latest
        self.ctx.monitor.all.return_value = samples
        self.env.policy = unittest.mock.Mock()
        self.env.wait_for_source = unittest.mock.Mock(side_effect=admission)
        self.env.metrics = unittest.mock.Mock(side_effect=scrape)
        self.env.cluster.node = unittest.mock.Mock(return_value=None)
        with unittest.mock.patch.object(e2e.time, "monotonic", return_value=10), unittest.mock.patch.object(e2e.time, "sleep"):
            self.ctx.enable(observe_rebuild=True, **e2e.REBUILD_SETTINGS)
        self.assertTrue(self.ctx.results[-1]["ok"], self.ctx.results)
        self.env.wait_for_source.assert_called_once_with(self.ctx.front.update_url, "fresh")
        self.env.metrics.assert_called_once()
        self.env.cluster.node.assert_called_once_with(self.b)

    def test_instance_ids_must_be_distinct_and_nonempty_even_when_the_sets_match(self) -> None:
        self.ctx.monitor = unittest.mock.Mock()
        sample = self.drain()
        self.ctx.monitor.latest.return_value = sample
        for ids, ok in [(("one", "two"), True), (("one", "one"), False), (("one", ""), False)]:
            with self.subTest(ids=ids):
                sample["nodes"][self.a]["machineId"], sample["nodes"][self.b]["machineId"] = ids
                self.ctx.instances = unittest.mock.Mock(return_value=dict.fromkeys(ids))
                self.ctx.check_one_instance_each(self.env.vms)
                self.assertEqual(self.ctx.results[-1]["ok"], ok)

    def test_long_gap_fails_even_if_sampling_recovers_or_the_scenario_ends(self) -> None:
        with unittest.mock.patch.object(e2e.time, "monotonic", return_value=0) as now:
            with e2e.Monitor(self.env) as monitor:
                now.return_value += 2 * e2e.SAMPLE_SECONDS
                monitor.sample()
                self.assertIsNone(monitor.latest()["available"], "no Deployment is normal outside workload scenarios")
            for recovered in (True, False):
                with self.subTest(recovered=recovered), self.assertRaisesRegex(StepError, "observation gap"):
                    with e2e.Monitor(self.env) as monitor:
                        now.return_value += e2e.MAX_SAMPLE_GAP + 1
                        if recovered:
                            monitor.sample()
                        with self.assertRaisesRegex(StepError, "observation gap"):
                            monitor.latest()
                    self.fail("an unobserved stretch must fail even without another wait")
                self.assertTrue(monitor.all(), "the timeline is still available for diagnostics")

    def test_gap_includes_both_reads_and_the_tail_from_the_last_start(self) -> None:
        with unittest.mock.patch.object(e2e.time, "monotonic", return_value=0) as now:
            def delayed(*args: str) -> dict:
                if args[-1] == "machineoperations":
                    now.return_value += 6
                return {"items": []}

            self.env.kubectl_json.side_effect = delayed
            # First read 0..6, next 11..17. Completions are only 11s apart.
            with self.assertRaisesRegex(StepError, "gap of 17.0s"):
                with e2e.Monitor(self.env) as monitor:
                    now.return_value += 5
                    monitor.sample()
            with self.assertRaisesRegex(StepError, "gap of 16.0s"):
                with e2e.Monitor(self.env):
                    now.return_value += 10
            with e2e.Monitor(self.env):
                now.return_value += 9  # exactly 15s


class CommandTest(unittest.TestCase):
    def test_parser(self) -> None:
        parser = e2e.build_parser()
        self.assertEqual(parser.parse_args(["run"]).scenarios, [])
        self.assertEqual(parser.parse_args(["run", "rolling", "boot-failure"]).scenarios, ["rolling", "boot-failure"])
        self.assertTrue(parser.parse_args(["test", "--keep"]).keep)
        self.assertEqual(list(e2e.SCENARIOS),
                         ["rolling", "status-repair", "silent-agent", "blocked-drain", "finalize-hold", "boot-failure", "rebuild",
                          "next-grant"])
        self.assertEqual(parser.parse_args(["run", "rebuild"]).scenarios, ["rebuild"])
        # Through the operator, unless --direct.
        self.assertFalse(parser.parse_args(["up"]).direct)
        self.assertTrue(parser.parse_args(["up", "--direct"]).direct)
        self.assertTrue(parser.parse_args(["test", "--direct", "--keep"]).direct)

    def test_vm(self) -> None:
        vm = e2e.VM(2, e2e.cluster.ClusterSpec(user="tester"))
        self.assertEqual((vm.name, vm.address, vm.ssh_port), ("acl-e2e-2", "192.168.114.11", e2e.SSH_PORT + 2))
        self.assertEqual(vm.state_dir, e2e.STATE / "vm2")


class ImagesTest(unittest.TestCase):
    """up offers the update at its IMAGE_VERSION, the key centerpivot and trident-acl-agent read."""

    def images(self, base: tuple[str, str], update: tuple[str, str]) -> dict:
        """images() for a base and an update, each a tag and the IMAGE_VERSION its metadata has."""
        rows = [{"kind": "iso", "tag": base[0], "imageVersion": ""}]
        for tag, image_version in (base, update):
            rows.append({"kind": "cosi", "tag": tag, "versionId": "3.0." + tag.split(".")[0],
                         "imageVersion": image_version, "metadataSha384": SHA384, "size": 1,
                         "path": f"/cache/{tag}.cosi"})

        def abupdate(*args: str, **_: object) -> subprocess.CompletedProcess[str]:
            listing = json.dumps({"images": rows}) if args[-2:] == ("image", "list") else ""
            return subprocess.CompletedProcess(list(args), 0, listing, "")

        environment = {"ACL_AB_BASE_TAG": base[0], "ACL_AB_UPDATE_TAG": update[0]}
        with unittest.mock.patch.object(e2e.VM, "abupdate", side_effect=abupdate), \
                unittest.mock.patch.dict(e2e.os.environ, environment):
            return e2e.E2E(e2e.cluster.ClusterSpec(user="tester"), {}).images()

    def test_the_tag_names_the_image_version(self) -> None:
        # ACL's builds leave IMAGE_VERSION out of their COSI's metadata.
        update = self.images(("20261128.1", ""), ("20261129.1", ""))
        self.assertEqual((update["version"], update["baseVersion"]), ("3.20261129.1", "3.20261128.1"))
        self.assertEqual((update["tag"], update["path"], update["filename"]),
                         ("20261129.1", "/cache/20261129.1.cosi", "acl-20261129.1.cosi"))

    def test_the_metadatas_image_version_comes_first(self) -> None:
        update = self.images(("20261128.1", "3.20261128.7"), ("20261129.1", "3.20261129.7"))
        self.assertEqual((update["version"], update["baseVersion"]), ("3.20261129.7", "3.20261128.7"))

    def test_builds_need_an_image_version(self) -> None:
        with self.assertRaisesRegex(StepError, "the base, hello, has no IMAGE_VERSION"):
            self.images(("hello", ""), ("20261129.1", ""))
        with self.assertRaisesRegex(StepError, "the update, latest, has no IMAGE_VERSION"):
            self.images(("20261128.1", ""), ("latest", ""))

    def test_the_update_needs_another_version(self) -> None:
        with self.assertRaisesRegex(StepError, "has to differ"):
            self.images(("20261128.1", "3.20261128.1"), ("20261129.1", "3.20261128.1"))


class OperatorChartTest(unittest.TestCase):
    """up installs the operator from its own chart, with the image it loads into kind."""

    def test_one_replica_of_the_loaded_image(self) -> None:
        # Rendered with a Helm that's here already, and runs, so the test never downloads one.
        found = [c for c in (str(e2e.REPO / "bin" / "helm"), shutil.which("helm"))
                 if c and Path(c).is_file() and e2e.host_run([c, "version", "--short"]).returncode == 0]
        if not found:
            self.skipTest("no working Helm in bin/ or on PATH")
        must = e2e.must

        def build(cmd: list[str], **kwargs: object) -> str:
            # Everything but the image build runs.
            return "" if cmd[0] == "podman" else must(cmd, **kwargs)

        with tempfile.TemporaryDirectory() as directory, \
                unittest.mock.patch.object(e2e, "BUILD", Path(directory)), \
                unittest.mock.patch.object(e2e, "helm", return_value=found[0]), \
                unittest.mock.patch.object(e2e, "must", side_effect=build):
            e2e.E2E(e2e.cluster.ClusterSpec(user="tester"), {}).build_operator()
            output = Path(directory) / "manifests" / "unbounded-operator"
            deployment = (output / "04-deployment.yaml").read_text()
            configmap = (output / "03-configmap.yaml").read_text()
        self.assertRegex(deployment, r"\n  replicas: 1\n")
        self.assertIn(f"image: {e2e.OPERATOR_IMAGE}\n", deployment)
        self.assertIn("imagePullPolicy: IfNotPresent\n", deployment)
        # The API server the VMs reach, which machina gives the nodes it joins.
        server = e2e.cluster.ClusterSpec(user="tester").api_server
        self.assertIn(f'UNBOUNDED_API_SERVER_ENDPOINT: "https://{server}"', configmap)


class StateDirTest(unittest.TestCase):
    """up claims only a directory it can call its own, and down and test remove only what up made."""

    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.state = Path(directory.name)
        for name, path in {"STATE": self.state, "STATE_FILE": self.state / "e2e.json", "RUNS": self.state / "runs"}.items():
            patcher = unittest.mock.patch.object(e2e, name, path)
            patcher.start()
            self.addCleanup(patcher.stop)

    def test_unclaimed(self) -> None:
        self.assertEqual(e2e.unclaimed(self.state / "new"), "")
        self.assertEqual(e2e.unclaimed(self.state), "")
        (self.state / "runs").mkdir()
        self.assertEqual(e2e.unclaimed(self.state), "", "an earlier run's artifacts")
        (self.state / "notes.txt").write_text("mine\n")
        self.assertIn("holds notes.txt, which up didn't make", e2e.unclaimed(self.state))
        (self.state / "e2e.json").write_text("{}\n")
        self.assertIn("has an environment already", e2e.unclaimed(self.state))

    def test_made_by_up(self) -> None:
        names = [path.name for path in e2e.made_by_up(self.state, 2)]
        self.assertEqual(names, ["kubeconfig", "build", "tls", "cluster", "vm1", "vm2", "e2e.json"])
        self.assertNotIn("runs", names)

    def start_rebuild(self, *, delete_error: BaseException | None = None) -> tuple[e2e.E2E, e2e.VM, dict]:
        spec = e2e.cluster.ClusterSpec()
        env = e2e.E2E(spec, {"cluster": spec.to_dict(), "nodes": {}, "configuration": {
            "nodeLabels": {e2e.MANAGED_LABEL: "true", "unbounded-cloud.io/site": e2e.SITE}}})
        vm = env.vms[0]
        joined = node(vm.name)
        env.record["nodes"][vm.name] = e2e.cluster.node_record(joined, e2e.PREFIX)
        env.cluster.node = unittest.mock.Mock(return_value=joined)
        env.kubectl = unittest.mock.Mock(side_effect=delete_error)
        env.assign_configuration = unittest.mock.Mock()
        if delete_error:
            with self.assertRaises(type(delete_error)):
                env.rebuild(vm, 2)
        else:
            env.rebuild(vm, 2)
        replacement = node(vm.name)
        replacement["metadata"].update(uid="replacement", labels={e2e.CONFIG_VERSION_LABEL: "rebuilt"}, annotations={})
        env.cluster.node.return_value = replacement
        return env, vm, replacement

    def test_delete_interrupted_after_the_api_accepted_it(self) -> None:
        _, vm, replacement = self.start_rebuild(delete_error=KeyboardInterrupt())
        env = e2e.E2E.load()
        env.cluster.node = unittest.mock.Mock(return_value=replacement)
        self.assertEqual(env.node_for_reset(vm), replacement)
        self.assertEqual(e2e.E2E.load().record["nodes"][vm.name]["uid"], "replacement")

    def test_failed_delete_leaves_the_original_uid_without_a_spare_intent(self) -> None:
        for error in (StepError("delete refused"), KeyboardInterrupt()):
            with self.subTest(error=type(error)):
                _, vm, replacement = self.start_rebuild(delete_error=error)
                env = e2e.E2E.load()
                original = node(vm.name)
                env.cluster.node = unittest.mock.Mock(return_value=original)
                self.assertEqual(env.node_for_reset(vm), original)
                self.assertNotIn("rebuilding", e2e.E2E.load().record["nodes"][vm.name])
                env.cluster.node.return_value = replacement
                with self.assertRaisesRegex(StepError, "unrecognized UID"):
                    env.node_for_reset(vm)

    def test_missing_node_requires_intent_bound_to_the_recorded_uid(self) -> None:
        env, vm, _ = self.start_rebuild()
        env.cluster.node.return_value = None
        record = env.record["nodes"][vm.name]
        for intent in (None, True, {"uid": "some-other-node", "restoring": True}):
            with self.subTest(intent=intent), unittest.mock.patch.object(e2e.VM, "ssh") as ssh:
                record["rebuilding"] = intent
                with self.assertRaisesRegex(StepError, "matching rebuild intent"):
                    env.ensure_node(vm)
                ssh.assert_not_called()

    def test_kubelet_restart_only_accepts_the_joined_configuration(self) -> None:
        env, vm, replacement = self.start_rebuild()
        env.cluster.node.return_value = None
        self.assertIsNone(env.node_for_reset(vm, restoring=True))
        joined = env.record["configuration"]["nodeLabels"]
        before = env.record["nodes"][vm.name]["uid"]
        for labels in ({}, {e2e.MANAGED_LABEL: "true"}, {**joined, e2e.CONFIG_VERSION_LABEL: "rebuilt"},
                       {**joined, e2e.PAUSED_LABEL: "true"}, joined):
            with self.subTest(labels=labels), unittest.mock.patch.object(e2e.VM, "ssh") as ssh:
                env = e2e.E2E.load()
                replacement["metadata"]["labels"] = labels
                env.cluster.node = unittest.mock.Mock(side_effect=[None, replacement])
                env.cluster.reset_to = unittest.mock.Mock()
                if labels == joined:
                    env.ensure_node(vm)
                    env.cluster.reset_to.assert_called_once()
                    saved = e2e.E2E.load().record["nodes"][vm.name]
                    self.assertEqual(saved["uid"], "replacement")
                    self.assertNotIn("rebuilding", saved)
                else:
                    with self.assertRaisesRegex(StepError, "joined configuration"):
                        env.ensure_node(vm)
                    env.cluster.reset_to.assert_not_called()
                    self.assertEqual(e2e.E2E.load().record["nodes"][vm.name]["uid"], before)
                ssh.assert_called_once()

    def test_reset_interrupted_after_the_snapshot_registered_again(self) -> None:
        env, vm, replacement = self.start_rebuild()
        replacement["metadata"]["labels"] = env.record["configuration"]["nodeLabels"]
        with self.assertRaisesRegex(StepError, "rebuild's configuration"):
            env.node_for_reset(vm)  # joined labels aren't enough before a restore
        env.cluster.node.return_value = None
        env.node_for_reset(vm, restoring=True)
        env = e2e.E2E.load()
        env.cluster.node = unittest.mock.Mock(return_value=replacement)
        self.assertEqual(env.node_for_reset(vm), replacement)
        self.assertEqual(e2e.E2E.load().record["nodes"][vm.name]["uid"], "replacement")

    def test_failed_rebuild_keeps_the_new_uid_and_joined_annotations(self) -> None:
        for failure in ("switch", "load", "delete"):
            with self.subTest(failure=failure):
                env, vm, replacement = self.start_rebuild()
                env.load_centerpivot = unittest.mock.Mock(side_effect=StepError("load failed") if failure == "load" else None)
                env.kubectl.side_effect = StepError("delete failed")
                with unittest.mock.patch.object(e2e, "poll", return_value=failure != "switch"), \
                        unittest.mock.patch.object(e2e.VM, "machines", return_value=["kube1"]), \
                        self.assertRaisesRegex(StepError, {"switch": "didn't switch", "load": "load failed",
                                                          "delete": "delete failed"}[failure]):
                    env.after_rebuild(vm, "kube1")
                saved = e2e.E2E.load().record["nodes"][vm.name]
                patch = e2e.cluster.reset_patch(replacement, saved, e2e.PREFIX)
                self.assertIn(e2e.AGENT_INFO, patch["metadata"]["annotations"])

    def test_reset_can_finish_only_the_recorded_rebuild_once(self) -> None:
        _, vm, replacement = self.start_rebuild()
        env = e2e.E2E.load()  # the scenario ended before after_rebuild
        unrelated = node(vm.name)
        unrelated["metadata"]["uid"] = "other"
        env.cluster.node = unittest.mock.Mock(return_value=unrelated)
        with self.assertRaisesRegex(StepError, "hasn't registered"):
            env.node_for_reset(vm)
        env.cluster.node.return_value = replacement
        self.assertEqual(env.node_for_reset(vm), replacement)
        saved = e2e.E2E.load().record["nodes"][vm.name]
        self.assertEqual(saved["uid"], "replacement")
        replacement["metadata"]["uid"] = "another"
        with self.assertRaisesRegex(StepError, "unrecognized UID"):
            env.node_for_reset(vm)
        with self.assertRaisesRegex(StepError, "unrecognized UID"):
            env.rebuild(vm, 2)
        with self.assertRaisesRegex(StepError, "unrecognized UID"):
            env.ensure_node(vm)
        self.assertEqual(e2e.E2E.load().record["nodes"][vm.name], saved)

    def test_down_leaves_a_directory_without_an_environment(self) -> None:
        (self.state / "notes.txt").write_text("mine\n")
        (self.state / "build").mkdir()
        e2e.cmd_down(argparse.Namespace())
        self.assertTrue((self.state / "notes.txt").is_file())
        self.assertTrue((self.state / "build").is_dir(), "without the record, nothing is up's to remove")

    def test_down_removes_only_what_up_made(self) -> None:
        (self.state / "e2e.json").write_text(json.dumps({"cluster": e2e.cluster.ClusterSpec(user="tester").to_dict()}))
        for name in ("build", "tls", "runs"):
            (self.state / name).mkdir()
        (self.state / "kubeconfig").write_text("apiVersion: v1\n")
        (self.state / "notes.txt").write_text("mine\n")
        environment = unittest.mock.MagicMock()
        environment.vms = []
        environment.cluster.delete.return_value = []
        with unittest.mock.patch.object(e2e, "E2E", return_value=environment):
            e2e.cmd_down(argparse.Namespace())
        self.assertEqual(sorted(path.name for path in self.state.iterdir()), ["notes.txt", "runs"])

    def test_down_attempts_every_cleanup_but_only_a_vm_failure_keeps_the_record(self) -> None:
        env = e2e.E2E(e2e.cluster.ClusterSpec(), {})
        env.record["cluster"] = env.spec.to_dict()
        env.save()
        for vm in env.vms:
            vm.state_dir.mkdir()
        env.nebraska.run = unittest.mock.Mock(return_value=subprocess.CompletedProcess([], 1, "", "pod failed"))
        env.cluster.delete = unittest.mock.Mock(return_value=["kind failed", "bridge failed"])
        with unittest.mock.patch.object(e2e, "E2E", return_value=env), \
                unittest.mock.patch.object(e2e, "log") as log, \
                unittest.mock.patch.object(e2e.VM, "abupdate", side_effect=[StepError("vm failed"), None]) as down:
            with self.assertRaisesRegex(StepError, "vm failed"):
                e2e.cmd_down(argparse.Namespace())
            self.assertEqual(down.call_count, 2)
            self.assertTrue(e2e.STATE_FILE.exists())
            down.side_effect = None
            e2e.cmd_down(argparse.Namespace())
            self.assertFalse(e2e.STATE_FILE.exists())
            for failure in ("pod failed", "kind failed", "bridge failed"):
                warnings = [call.args[0] for call in log.call_args_list if call.args[0].startswith("warning:")]
                self.assertEqual(sum(failure in line for line in warnings), 2, warnings)

    def test_test_leaves_an_environment_it_didnt_make(self) -> None:
        (self.state / "e2e.json").write_text("{}\n")
        with unittest.mock.patch.object(e2e, "cmd_up") as up, unittest.mock.patch.object(e2e, "cmd_down") as down:
            with self.assertRaises(SystemExit):
                e2e.cmd_test(argparse.Namespace(keep=False))
        up.assert_not_called()
        down.assert_not_called()
        self.assertTrue((self.state / "e2e.json").is_file())

    def test_test_removes_the_environment_it_made(self) -> None:
        with unittest.mock.patch.object(e2e, "cmd_up") as up, unittest.mock.patch.object(e2e, "cmd_down") as down, \
                unittest.mock.patch.object(e2e, "run_scenarios", return_value=0):
            with self.assertRaises(SystemExit) as exited:
                e2e.cmd_test(argparse.Namespace(keep=False))
        self.assertEqual(exited.exception.code, 0)
        up.assert_called_once()
        down.assert_called_once()

    def serving(self) -> contextlib.AbstractContextManager[None]:
        """A demo's serve, holding the lock on its record, as it does while it runs."""
        build = self.state / "build"
        build.mkdir(exist_ok=True)
        patcher = unittest.mock.patch.object(e2e, "BUILD", build)
        patcher.start()
        self.addCleanup(patcher.stop)
        stack = contextlib.ExitStack()
        record = stack.enter_context((build / e2e.FRONT_RECORD).open("a+"))
        fcntl.flock(record, fcntl.LOCK_EX)
        record.write('{"port": 1}')
        record.flush()
        return stack

    def environment(self) -> unittest.mock.MagicMock:
        environment = unittest.mock.MagicMock()
        environment.record = {"nodes": {}}
        environment.vms = []
        environment.cluster.delete.return_value = []
        return environment

    def test_a_run_leaves_a_demo_alone(self) -> None:
        environment = self.environment()
        with unittest.mock.patch.object(e2e.E2E, "load", return_value=environment):
            with self.serving(), self.assertRaisesRegex(StepError, "serve is running"):
                e2e.run_scenarios(["rolling"])
            # Nothing changed: Nebraska's database would have been replaced first.
            environment.cluster.ensure.assert_not_called()
            environment.nebraska.start.assert_not_called()
            self.assertFalse(e2e.front_running(), "a serve that stopped doesn't count")
            with e2e.exclusive(), self.assertRaisesRegex(StepError, "using the environment"):
                e2e.run_scenarios(["rolling"])
            environment.nebraska.start.assert_not_called()

    def test_a_run_looks_for_a_serve_with_the_environment_held(self) -> None:
        # Otherwise a serve could start between the look and the run.
        def running() -> bool:
            with self.assertRaisesRegex(StepError, "using the environment"), e2e.exclusive():
                pass
            return False

        environment = self.environment()
        with unittest.mock.patch.object(e2e.E2E, "load", return_value=environment), \
                unittest.mock.patch.object(e2e, "front_running", side_effect=running) as front, \
                unittest.mock.patch.object(e2e, "run_held", return_value=0):
            self.assertEqual(e2e.run_scenarios(["rolling"]), 0)
        front.assert_called_once()

    def test_one_run_or_demo_action_at_a_time(self) -> None:
        with e2e.exclusive():
            with self.assertRaisesRegex(StepError, "using the environment"), e2e.exclusive():
                pass
        with e2e.exclusive():
            pass
        with unittest.mock.patch.object(e2e, "STATE", self.state / "missing"), \
                self.assertRaisesRegex(StepError, "no environment"), e2e.exclusive():
            pass

    def test_down_leaves_a_demo_alone(self) -> None:
        (self.state / "e2e.json").write_text(json.dumps({"cluster": e2e.cluster.ClusterSpec(user="tester").to_dict()}))
        environment = self.environment()
        with unittest.mock.patch.object(e2e, "E2E", return_value=environment):
            with self.serving(), self.assertRaisesRegex(StepError, "serve is running"):
                e2e.cmd_down(argparse.Namespace())
            # As while the demo's up builds the environment, after it records it.
            with e2e.exclusive(), self.assertRaisesRegex(StepError, "using the environment"):
                e2e.cmd_down(argparse.Namespace())
        environment.cluster.delete.assert_not_called()
        self.assertTrue((self.state / "e2e.json").is_file())

    def test_down_without_a_directory(self) -> None:
        with unittest.mock.patch.object(e2e, "STATE", self.state / "missing"):
            e2e.cmd_down(argparse.Namespace())

    def test_up_holds_the_environment_until_it_finishes(self) -> None:
        def building(environment: e2e.E2E) -> None:
            self.assertTrue((self.state / "e2e.json").is_file(), "the record comes first")
            with self.assertRaisesRegex(StepError, "using the environment"):
                e2e.cmd_down(argparse.Namespace())

        with unittest.mock.patch.object(e2e, "check_prerequisites"), unittest.mock.patch.object(e2e, "up", side_effect=building) as up:
            e2e.cmd_up(argparse.Namespace())
            up.assert_called_once()
            self.assertTrue((self.state / "e2e.json").is_file(), "down removed nothing")
            # And up waits its turn.
            (self.state / "e2e.json").unlink()
            with e2e.exclusive(), self.assertRaisesRegex(StepError, "using the environment"):
                e2e.cmd_up(argparse.Namespace())
            up.assert_called_once()


    def run_held(self, environment: unittest.mock.MagicMock, second: Callable[[object], None]) -> int:
        """run_held, with fake scenarios: the first passes, and the second does what second does."""
        environment.record["update"] = {"filename": "update.cosi", "path": "/cache/update.cosi"}
        environment.operator = True
        environment.activate = environment.policy
        context = unittest.mock.MagicMock(results=[self.result])
        context.failed.return_value = False
        scenarios = {"first": ("passes", lambda _: None), "second": ("does something else", second)}
        with unittest.mock.patch.object(e2e, "Context", return_value=context), \
                unittest.mock.patch.object(e2e.serve, "Front"), unittest.mock.patch.object(e2e.serve, "make_tls"), \
                unittest.mock.patch.dict(e2e.SCENARIOS, scenarios, clear=True):
            return e2e.run_held(environment, ["first", "second"])

    result = {"scenario": "first", "check": "it ran", "ok": True, "detail": ""}

    def written(self) -> list[dict[str, object]]:
        path = sorted(self.state.glob("runs/*/results.json"))[-1]
        results = json.loads(path.read_text())
        path.unlink()
        return results

    def test_an_interrupted_run_stops_new_updates_and_keeps_the_app(self) -> None:
        def interrupt(_: object) -> None:
            raise KeyboardInterrupt

        def terminate(_: object) -> None:
            e2e.terminated(signal.SIGTERM, None)

        for name, second in (("Ctrl-C", interrupt), ("SIGTERM", terminate)):
            for stop_fails in (False, True):
                with self.subTest(name, stop_fails=stop_fails):
                    environment = self.environment()
                    environment.stop_new_updates.side_effect = StepError("the API server is gone") if stop_fails else None
                    with self.assertRaises((KeyboardInterrupt, SystemExit)):
                        self.run_held(environment, second)
                    environment.stop_new_updates.assert_called_once_with()
                    # An update under way keeps its app, which the node admission policy allows.
                    environment.policy.assert_not_called()
                    calls = [call[0] for call in environment.mock_calls]
                    self.assertLess(calls.index("stop_new_updates"), len(calls) - 1 - calls[::-1].index("collect"),
                                    "new updates stop before the diagnostics")
                    self.assertEqual(self.written(), [self.result], "the scenarios that finished")

    def test_a_run_stopped_outside_a_scenario_stops_new_updates(self) -> None:
        # While Nebraska starts, as SIGTERM ends it: a walk may have left the Site giving slots.
        environment = self.environment()
        environment.nebraska.start.side_effect = SystemExit(128 + signal.SIGTERM)
        with self.assertRaises(SystemExit):
            self.run_held(environment, lambda _: None)
        environment.stop_new_updates.assert_called_once_with()
        self.assertEqual(self.written(), [])
        # While the run pauses centerpivot at its end.
        environment = self.environment()
        environment.policy.side_effect = KeyboardInterrupt
        with self.assertRaises(KeyboardInterrupt):
            self.run_held(environment, lambda _: None)
        environment.stop_new_updates.assert_called_once_with()
        self.assertEqual(self.written(), [self.result, self.result])

    def test_a_run_that_ends_pauses_centerpivot(self) -> None:
        environment = self.environment()
        self.assertEqual(self.run_held(environment, lambda _: None), 0)
        environment.policy.assert_called_once_with(environment.paused_policy.return_value)
        environment.stop_new_updates.assert_not_called()
        self.assertEqual(self.written(), [self.result, self.result])
        # Its checks passed, but centerpivot is still on.
        environment = self.environment()
        environment.policy.side_effect = StepError("the API server is gone")
        self.assertEqual(self.run_held(environment, lambda _: None), 1)
        self.assertEqual(self.written(), [self.result, self.result])

    def test_pause_policy_preserves_source_and_deadlines(self) -> None:
        env = e2e.E2E(e2e.cluster.ClusterSpec(), {})
        policy = {"name": "workers", "maxUnavailable": 2, "apps": [{"appID": "test.os"}], "statusDeadline": "5m"}
        cm = {"data": {"policies.yaml": json.dumps({"policies": [policy]})}}
        with unittest.mock.patch.object(env, "kubectl_json", return_value=cm), unittest.mock.patch.object(env, "kubectl") as patch:
            env.stop_new_updates()
        patch.assert_called_once()
        data = json.loads(patch.call_args.args[-1])["data"]
        self.assertEqual(json.loads(data["policies.yaml"]), {"policies": [{**policy, "maxUnavailable": 0}]})

    def test_sigterm_unwinds(self) -> None:
        previous = signal.getsignal(signal.SIGTERM)
        self.addCleanup(signal.signal, signal.SIGTERM, previous)
        parser = unittest.mock.MagicMock()
        parser.parse_args.return_value = argparse.Namespace(func=lambda _: None)
        with unittest.mock.patch.object(e2e, "build_parser", return_value=parser):
            e2e.main()
        self.assertIs(signal.getsignal(signal.SIGTERM), e2e.terminated)
        # A real SIGTERM, in a process of its own, runs what's in finally, as Ctrl-C does.
        unwound = self.state / "unwound"
        program = ("import pathlib, signal, sys, time\n"
                   f"sys.path.insert(0, {str(Path(e2e.__file__).parent)!r})\n"
                   "import centerpivot_e2e\n"
                   "signal.signal(signal.SIGTERM, centerpivot_e2e.terminated)\n"
                   "try:\n"
                   "    print('ready', flush=True)\n"
                   "    time.sleep(60)\n"
                   "finally:\n"
                   f"    pathlib.Path({str(unwound)!r}).write_text('yes')\n")
        with subprocess.Popen([sys.executable, "-c", program], stdout=subprocess.PIPE, text=True) as child:
            self.assertEqual(child.stdout.readline().strip(), "ready")
            child.send_signal(signal.SIGTERM)
            self.assertEqual(child.wait(timeout=30), 128 + signal.SIGTERM)
        self.assertEqual(unwound.read_text(), "yes")

class ResetTest(unittest.TestCase):
    """Each scenario, and each walk of the demo, starts from the joined snapshot."""

    def context(self, install: str) -> tuple[e2e.Context, unittest.mock.MagicMock]:
        spec = e2e.cluster.ClusterSpec(user="tester")
        record = {"install": install, "update": {"version": "3.0.2", "baseVersion": "3.0.1"},
                  "configuration": {"version": 1, "nodeLabels": {e2e.MANAGED_LABEL: "true", e2e.APP_LABEL: "acl"}},
                  "nodes": {f"acl-e2e-{n}": {"uid": f"uid-{n}", "annotations": {}} for n in (1, 2)}}
        env = e2e.E2E(spec, record)
        env.cluster = unittest.mock.MagicMock()
        env.cluster.node.side_effect = lambda name: {"metadata": {"name": name, "uid": record["nodes"][name]["uid"]}}
        env.kubectl = unittest.mock.MagicMock(return_value=subprocess.CompletedProcess([], 0, "", ""))
        env.policy = unittest.mock.MagicMock()
        env.install_policy = unittest.mock.MagicMock()
        env.assign_configuration = unittest.mock.MagicMock()
        env.ensure_node = unittest.mock.MagicMock()
        for patcher in (unittest.mock.patch.object(e2e.VM, "abupdate"),):
            patcher.start()
            self.addCleanup(patcher.stop)
        return e2e.Context(env, unittest.mock.MagicMock(omaha=[]), "rolling", Path("unused")), env

    def test_a_reset_returns_the_labels_a_person_changed(self) -> None:
        ctx, env = self.context(e2e.INSTALL_OPERATOR)
        ctx.reset()
        patches = [call.args for call in env.kubectl.call_args_list if call.args[:2] == ("patch", "node")]
        self.assertEqual([args[2] for args in patches], ["acl-e2e-1", "acl-e2e-2"])
        labels = json.loads(patches[0][-1])["metadata"]["labels"]
        # As joined: managed and app; a canary, a pause, or a track someone set go, as does a rebuild's label.
        self.assertEqual(labels, {e2e.MANAGED_LABEL: "true", e2e.APP_LABEL: "acl", e2e.CANARY_LABEL: None,
                                  e2e.PAUSED_LABEL: None, e2e.TRACK_LABEL: None, e2e.CONFIG_VERSION_LABEL: None})
        # A held node's autoscaler annotations go too, which the nodes joined without.
        annotations = json.loads(patches[0][-1])["metadata"]["annotations"]
        self.assertEqual(annotations, {"karpenter.sh/do-not-disrupt": None, f"{e2e.PREFIX}/do-not-disrupt": None,
                                       "cluster-autoscaler.kubernetes.io/scale-down-disabled": None,
                                       f"{e2e.PREFIX}/scale-down-disabled": None})
        env.policy.assert_called_once_with(env.paused_policy())

    def test_a_reset_pauses_a_direct_install(self) -> None:
        ctx, env = self.context(e2e.INSTALL_DIRECT)
        ctx.reset()
        env.install_policy.assert_called_once_with(env.paused_policy(), operations=True)

    def test_joined_labels(self) -> None:
        self.assertEqual(e2e.joined_labels({}), {e2e.MANAGED_LABEL: "true", e2e.CANARY_LABEL: None,
                                                 e2e.PAUSED_LABEL: None, e2e.APP_LABEL: None, e2e.TRACK_LABEL: None})
        record = {"configuration": {"nodeLabels": {e2e.MANAGED_LABEL: "true", e2e.TRACK_LABEL: "canary",
                                                   "unbounded-cloud.io/site": "e2e"}}}
        labels = e2e.joined_labels(record)
        self.assertEqual(labels[e2e.TRACK_LABEL], "canary")
        self.assertNotIn("unbounded-cloud.io/site", labels, "only the labels a scenario or the demo changes")


class TimelineHelpersTest(unittest.TestCase):
    def test_caught_staging(self) -> None:
        def sample(phase: str, request: str = "", version: str = "3.0.1") -> dict:
            return {"nodes": {"a": {"phase": phase, "ready": True, "request": request, "version": version,
                                    "targetVersion": "3.0.2"}}}

        self.assertFalse(e2e.caught_staging("a", sample("Idle"), "3.0.2"), "not yet")
        self.assertFalse(e2e.caught_staging("a", sample("Checking"), "3.0.2"))
        self.assertFalse(e2e.caught_staging("a", sample("Staging"), "3.0.2"), "before its request")
        self.assertTrue(e2e.caught_staging("a", sample("Staging", '{"nodeUpdateId":"stage"}'), "3.0.2"))
        # Missed: waiting for a Staging that won't come would take the whole timeout.
        for missed in (sample("Draining"), sample("Restarting"), sample("Idle", version="3.0.2")):
            with self.subTest(missed["nodes"]["a"]["phase"]), self.assertRaisesRegex(StepError, "went past Staging"):
                e2e.caught_staging("a", missed, "3.0.2")

    def test_settled_hold(self) -> None:
        held = {"phase": "Held", "grant": False, "confirm": False, "endGrant": False, "workloads": 0}
        self.assertTrue(e2e.settled_hold(held))
        for change in ({"phase": "Idle"}, {"endGrant": True}, {"grant": True}, {"confirm": True}, {"workloads": 1}):
            self.assertFalse(e2e.settled_hold({**held, **change}), change)

    def test_happened_since(self) -> None:
        since = datetime.datetime(2026, 12, 10, 1, 0, tzinfo=datetime.timezone.utc)
        self.assertTrue(e2e.happened_since({"eventTime": "2026-12-10T01:14:02.123456Z"}, since))
        self.assertTrue(e2e.happened_since({"eventTime": None, "lastTimestamp": "2026-12-10T01:00:00Z"}, since))
        self.assertFalse(e2e.happened_since({"lastTimestamp": "2026-12-10T00:59:59Z"}, since), "an earlier scenario's")
        self.assertTrue(e2e.happened_since({"eventTime": "2026-12-10T00:50:00.000000Z",
                                            "series": {"count": 2, "lastObservedTime": "2026-12-10T01:02:00.000000Z"}},
                                           since), "a repeat of an earlier one")
        self.assertFalse(e2e.happened_since({}, since))


class NebraskaPayloadTest(unittest.TestCase):
    def test_package(self) -> None:
        package = nebraska.package_payload("app", version="3.0.20261106", base_url="https://h:1/images/",
                                           filename="acl.cosi", size=123, sha384=SHA384.upper())
        self.assertEqual((package["type"], package["arch"], package["size"]), (4, 1, "123"))
        self.assertEqual(package["labels"], {"cosi.metadata.sha384": SHA384})
        self.assertEqual(base64.b64decode(package["hash"]).hex(), SHA384)
        for problem in ({"base_url": "https://h:1/images"}, {"sha384": "abc"}, {"sha384": "zz" * 48}):
            with self.subTest(problem=problem), self.assertRaises(StepError):
                nebraska.package_payload("app", **{"version": "1.0.0", "base_url": "https://h/", "filename": "a",
                                                   "size": 1, "sha384": SHA384, **problem})

    def test_group(self) -> None:
        group = nebraska.group_payload("g", "channel", "e2e", 120)
        self.assertEqual((group["track"], group["channel_id"], group["policy_update_timeout"]), ("e2e", "channel", "120 minutes"))
        # Safe mode would turn the group's updates off when the service ends a grant.
        self.assertFalse(group["policy_safe_mode"])
        self.assertTrue(group["policy_updates_enabled"])

    def test_instances_of_the_app(self) -> None:
        # The list has a row for each app an instance checked in to, from the instance's other apps too.
        rows = {"instances": [
            {"id": "a", "application": {"application_id": "app-1", "status": 3}},
            {"id": "a", "application": {"application_id": "app-0", "status": 4}},
            {"id": "b", "application": {"application_id": "app-1", "status": 4}},
        ]}
        server = nebraska.Nebraska(name="neb", port=18000, work_dir=Path("/nonexistent"), run=subprocess.run,
                                   log=lambda _: None)
        server.request = lambda method, path, body=None: rows  # type: ignore[method-assign]
        app = nebraska.App(id="app-1", name="x", track="e2e", group_id="g", channel_id="c", package_id="p", version="1")
        self.assertEqual([(row["id"], row["application"]["status"]) for row in server.instances(app)], [("a", 3), ("b", 4)])

    def test_moving_the_channel(self) -> None:
        calls: list[tuple[str, str, dict | None]] = []

        def request(method: str, path: str, body: dict | None = None) -> dict:
            calls.append((method, path, body))
            return {"id": "package-2"}

        server = nebraska.Nebraska(name="neb", port=18000, work_dir=Path("/nonexistent"), run=subprocess.run,
                                   log=lambda _: None)
        server.request = request  # type: ignore[method-assign]
        app = nebraska.App(id="app-1", name="x", track="e2e", group_id="g", channel_id="c", package_id="p", version="1")

        package = server.add_package(app, version="3.20261129.1001", base_url="https://h:1/images/",
                                     filename="acl.cosi", size=1, sha384=SHA384)
        server.point_channel(app, package)

        self.assertEqual([(method, path) for method, path, _ in calls],
                         [("POST", "/api/apps/app-1/packages"), ("PUT", "/api/apps/app-1/channels/c")])
        self.assertEqual(calls[0][2]["version"], "3.20261129.1001")  # type: ignore[index]
        self.assertEqual(calls[1][2], nebraska.channel_payload("app-1", "x", "package-2"))

    def test_pod(self) -> None:
        calls: list[list[str]] = []

        def run(cmd: list[str], *, input: str | None = None, timeout: float | None = None,
                stream: bool = False) -> subprocess.CompletedProcess[str]:
            calls.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, "", "")

        server = nebraska.Nebraska(name="neb", port=18000, work_dir=Path("/nonexistent"), run=run, log=lambda _: None)
        server.healthy = lambda: True  # type: ignore[method-assign]
        server.start()
        commands = [" ".join(cmd) for cmd in calls]
        self.assertEqual(commands[0], "podman pod rm -f --ignore neb")
        self.assertIn("podman pod create --name neb -p 127.0.0.1:18000:8000", commands)
        server_run = next(cmd for cmd in calls if "neb-server" in cmd)
        self.assertIn(f"NEBRASKA_DB_URL={nebraska.DB_URL}", server_run)
        self.assertIn("-auth-mode=noop", server_run)
        # The image exists, so build doesn't build it.
        calls.clear()
        server.build()
        self.assertEqual(calls, [["podman", "image", "exists", nebraska.IMAGE]])


if __name__ == "__main__":
    unittest.main()
