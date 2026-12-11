# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

import contextlib
import http.server
import io
import itertools
import json
import os
import shutil
import subprocess
import tempfile
import threading
import unittest
import urllib.parse
from pathlib import Path
from unittest.mock import patch

import e2e


def ready_node():
    return {
        "metadata": {"name": "e2e-agent-e2e", "uid": "node-uid"},
        "status": {"conditions": [{"type": "Ready", "status": "True"}]},
    }


def ready_machine():
    return {
        "spec": {"kubernetes": {"nodeRef": {"name": "e2e-agent-e2e"}}},
        "status": {"phase": "Ready"},
    }


def retry_snapshot(phase):
    return {
        "installID": "install-id", "phase": phase, "pid": "123",
        "appliedConfig": "digest", "nodeUID": "node-uid",
    }


def machine_event(machine, version):
    return {"type": "MODIFIED", "object": {
        **machine, "metadata": {"resourceVersion": version},
    }}


def watch_output(*events):
    return "\n".join(json.dumps(event, indent=2) for event in events)


class SSHRegistrationAssertions(unittest.TestCase):
    def test_requires_ready_machine_node_and_persisted_reference(self):
        self.assertEqual(e2e.assert_ssh_registration(
            "e2e-agent-e2e", "ubuntu-host", ready_machine(), [ready_node()]), "node-uid")
        for field in ("machine-phase", "node-ready", "reference", "missing-node", "extra-host-node"):
            machine, nodes = ready_machine(), [ready_node()]
            if field == "machine-phase":
                machine["status"]["phase"] = "Joining"
            elif field == "node-ready":
                nodes[0]["status"]["conditions"][0]["status"] = "False"
            elif field == "reference":
                machine["spec"]["kubernetes"].pop("nodeRef")
            elif field == "missing-node":
                nodes = []
            else:
                nodes.append({"metadata": {"name": "ubuntu-host"}})
            with self.subTest(field=field), self.assertRaises(SystemExit):
                e2e.assert_ssh_registration("e2e-agent-e2e", "ubuntu-host", machine, nodes)

    def test_retry_rejects_reset_replacement_or_restart(self):
        before, after = retry_snapshot("installing"), retry_snapshot("complete")
        e2e.assert_ssh_retry(before, after)
        for field, value in (("installID", "replacement"), ("nodeUID", "new-node"),
                             ("pid", "456"), ("appliedConfig", "changed"),
                             ("phase", "installing")):
            changed = {**after, field: value}
            with self.subTest(field=field), self.assertRaises(SystemExit):
                e2e.assert_ssh_retry(before, changed)
        for changed in ({**before, "phase": "complete"}, {**before, "pid": "0"},
                        {**before, "installID": ""}, {**before, "nodeUID": ""}):
            with self.subTest(before=changed), self.assertRaises(SystemExit):
                e2e.assert_ssh_retry(changed, after)
        with self.assertRaises(SystemExit):
            e2e.assert_ssh_retry({**before, "pid": "0"}, {**after, "pid": "0"})

    def test_machine_phase_wait_does_not_accept_joining_as_ready(self):
        with patch.object(e2e, "kubectl_capture", return_value='{"status":{"phase":"Joining"}}'), \
                patch.object(e2e.time, "monotonic", side_effect=[0, 0, 2]), \
                patch.object(e2e.time, "sleep"), self.assertRaises(SystemExit):
            e2e.wait_for_ssh_machine_phase("machine", "Ready", timeout_secs=1)

    def test_failed_watch_retains_transient_failure_before_provisioning(self):
        unrelated = {"status": {"phase": "Failed", "message": "Failed to get bootstrap token"}}
        blocked = {"status": {
            "phase": "Failed",
            "message": f"Provisioning failed: writing {e2e.DAEMON_BIN_DIR}/unbounded-agent-daemon-recovery.sh: is a directory",
        }}
        blocked_event = machine_event(blocked, "12")
        provisioning = machine_event({"status": {"phase": "Provisioning"}}, "13")
        output = watch_output(machine_event(unrelated, "11"), blocked_event, provisioning)
        with patch.object(e2e.subprocess, "run", side_effect=subprocess.TimeoutExpired(
                ["kubectl"], 1, output=output.encode())), \
                patch.object(e2e.time, "monotonic", side_effect=[0, 0]), \
                patch.object(e2e.time, "sleep"):
            result = e2e.wait_for_ssh_machine_phase("machine", "Failed", resource_version="10", timeout_secs=1)
        self.assertEqual(result, blocked_event["object"])

    def test_failure_watch_times_out_on_unrelated_errors(self):
        events = watch_output(
            machine_event({"status": {"phase": "Failed", "message": "unrelated"}}, "11"),
            machine_event({"status": {"phase": "Provisioning"}}, "12"),
        )
        with patch.object(e2e.subprocess, "run", side_effect=subprocess.TimeoutExpired(
                ["kubectl"], 1, output=events.encode())) as watch, \
                patch.object(e2e.time, "monotonic", side_effect=[0, 0, 2]), \
                self.assertRaises(SystemExit):
            e2e.wait_for_ssh_machine_phase("machine", "Failed", resource_version="10", timeout_secs=1)
        self.assertEqual(watch.call_count, 1)
        self.assertEqual(watch.call_args.kwargs["timeout"], 1)

    def test_watch_resumes_after_last_complete_event(self):
        unrelated = machine_event({"status": {"phase": "Failed", "message": "unrelated"}}, "11")
        blocked = machine_event({"status": {
            "phase": "Failed",
            "message": f"writing {e2e.DAEMON_BIN_DIR}/unbounded-agent-daemon-recovery.sh: is a directory",
        }}, "12")
        outputs = [
            watch_output(unrelated) + '\n{"type":"MODIFIED","object":',
            watch_output(blocked),
        ]
        with patch.object(e2e.subprocess, "run", side_effect=[
                subprocess.TimeoutExpired(["kubectl"], 15, output=output.encode()) for output in outputs
        ]) as watch, patch.object(e2e.time, "monotonic", side_effect=[0, 0, 1]):
            self.assertEqual(e2e.wait_for_ssh_machine_phase(
                "machine", "Failed", resource_version="10", timeout_secs=30), blocked["object"])
        self.assertEqual(watch.call_count, 2)
        for call, version in zip(watch.call_args_list, ("10", "11")):
            self.assertEqual(call.args[0][:3], [e2e.KUBECTL, "get", "--raw"])
            query = urllib.parse.parse_qs(urllib.parse.urlsplit(call.args[0][3]).query)
            self.assertEqual(query["resourceVersion"], [version])
            self.assertEqual(call.kwargs["timeout"], 15)

    def test_watch_uses_encoded_machine_collection_url(self):
        blocked = machine_event({"status": {
            "phase": "Failed",
            "message": f"writing {e2e.DAEMON_BIN_DIR}/unbounded-agent-daemon-recovery.sh: is a directory",
        }}, "12")
        with patch.object(e2e.subprocess, "run", return_value=subprocess.CompletedProcess(
                ["kubectl"], 0, watch_output(blocked), "")) as watch, \
                patch.object(e2e.time, "monotonic", side_effect=[0, 0]):
            e2e.wait_for_ssh_machine_phase(
                "site-machine", "Failed", resource_version="opaque+/=&?cursor", timeout_secs=3)
        command = watch.call_args.args[0]
        self.assertEqual(command[:3], [e2e.KUBECTL, "get", "--raw"])
        self.assertEqual(len(command), 4)
        url = urllib.parse.urlsplit(command[3])
        self.assertEqual(url.path, "/apis/unbounded-cloud.io/v1alpha3/machines")
        self.assertEqual(urllib.parse.parse_qs(url.query), {
            "watch": ["true"], "fieldSelector": ["metadata.name=site-machine"],
            "resourceVersion": ["opaque+/=&?cursor"], "timeoutSeconds": ["3"],
        })
        self.assertEqual(watch.call_args.kwargs["timeout"], 3)

    @unittest.skipUnless(shutil.which(e2e.KUBECTL), "kubectl is required for the CLI smoke")
    def test_real_kubectl_accepts_historical_watch_url(self):
        blocked = machine_event({"status": {
            "phase": "Failed",
            "message": f"writing {e2e.DAEMON_BIN_DIR}/unbounded-agent-daemon-recovery.sh: is a directory",
        }}, "12")
        body = watch_output(blocked, machine_event({"status": {"phase": "Provisioning"}}, "13")).encode()
        collection = json.dumps({
            "apiVersion": "unbounded-cloud.io/v1alpha3", "kind": "MachineList",
            "metadata": {"resourceVersion": "10"}, "items": [],
        }).encode()
        requests = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                requests.append(self.path)
                response = body if urllib.parse.urlsplit(self.path).query else collection
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(response)))
                self.end_headers()
                self.wfile.write(response)

            def log_message(self, *_args):
                pass

        scratch = e2e.REPO_ROOT / "tmp"
        scratch.mkdir(exist_ok=True)
        with http.server.HTTPServer(("127.0.0.1", 0), Handler) as server, \
                tempfile.TemporaryDirectory(prefix="ssh-registration-cli-", dir=scratch) as directory:
            config = Path(directory) / "kubeconfig"
            config.write_text(json.dumps({
                "apiVersion": "v1", "kind": "Config",
                "clusters": [{"name": "fixture", "cluster": {
                    "server": f"http://127.0.0.1:{server.server_port}",
                }}],
                "contexts": [{"name": "fixture", "context": {"cluster": "fixture", "user": "fixture"}}],
                "current-context": "fixture", "users": [{"name": "fixture", "user": {}}],
            }))
            thread = threading.Thread(target=lambda: server.serve_forever(poll_interval=0.01), daemon=True)
            thread.start()
            try:
                with patch.dict(os.environ, {"KUBECONFIG": str(config)}):
                    listing = json.loads(e2e.kubectl_capture([
                        "get", "--raw", "/apis/unbounded-cloud.io/v1alpha3/machines",
                    ]))
                    observed = e2e.wait_for_ssh_machine_phase(
                        "machine", "Failed",
                        resource_version=listing["metadata"]["resourceVersion"], timeout_secs=10)
            finally:
                server.shutdown()
                thread.join(timeout=2)
            self.assertFalse(thread.is_alive())
        self.assertEqual(observed, blocked["object"])
        self.assertEqual(len(requests), 2)
        self.assertEqual(requests[0], "/apis/unbounded-cloud.io/v1alpha3/machines")
        url = urllib.parse.urlsplit(requests[1])
        self.assertEqual(url.path, "/apis/unbounded-cloud.io/v1alpha3/machines")
        query = urllib.parse.parse_qs(url.query)
        self.assertEqual(query["watch"], ["true"])
        self.assertEqual(query["resourceVersion"], ["10"])
        self.assertEqual(query["fieldSelector"], ["metadata.name=machine"])
        self.assertGreaterEqual(int(query["timeoutSeconds"][0]), 1)
        self.assertLessEqual(int(query["timeoutSeconds"][0]), 10)

    def test_watch_does_not_skip_expired_history(self):
        error = {"type": "ERROR", "object": {"code": 410, "reason": "Expired"}}
        stderr = io.StringIO()
        with patch.object(e2e.subprocess, "run", return_value=subprocess.CompletedProcess(
                ["kubectl"], 0, watch_output(error), "")) as watch, \
                patch.object(e2e.time, "monotonic", side_effect=[0, 0]), \
                contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit):
            e2e.wait_for_ssh_machine_phase("machine", "Failed", resource_version="10", timeout_secs=1)
        self.assertIn("410", stderr.getvalue())
        self.assertEqual(watch.call_count, 1)


class SSHRegistrationPath(unittest.TestCase):
    def test_registers_without_node_ref_and_leaves_retry_to_machina(self):
        initial = {"spec": {"kubernetes": {}}, "metadata": {"resourceVersion": "99"},
                   "status": {"phase": "Provisioning"}}
        failed = machine_event({"status": {
            "phase": "Failed",
            "message": f"writing {e2e.DAEMON_BIN_DIR}/unbounded-agent-daemon-recovery.sh: is a directory",
        }}, "12")
        provisioning = machine_event({"status": {"phase": "Provisioning"}}, "13")
        machine_reads = iter([initial])
        node_reads = iter([[], [ready_node()]])

        def cluster_read(args):
            if args[:2] == ["get", "machines"]:
                return '{"metadata":{"resourceVersion":""},"items":[]}'
            if args == ["get", "--raw", "/apis/unbounded-cloud.io/v1alpha3/machines"]:
                return '{"metadata":{"resourceVersion":"10"},"items":[]}'
            if args[:2] == ["get", "nodes"]:
                return json.dumps({"items": next(node_reads)})
            if args[:2] == ["get", "machine"]:
                return json.dumps(next(machine_reads, ready_machine()))
            if args[:2] == ["get", "node"]:
                return json.dumps(ready_node())
            raise AssertionError(args)

        remote_reads = [
            subprocess.CompletedProcess([], 0, output, "") for output in (
                '{"installID":"install-id","phase":"installing"}', "123", "digest  applied-config",
                '{"installID":"install-id","phase":"complete"}', "123", "digest  applied-config",
            )
        ]
        with patch.object(e2e, "AGENT_MACHINE_NAME", "agent-e2e"), \
                patch.object(e2e, "E2E_SITE_NAME", "e2e"), \
                patch.object(e2e, "wait_for_cloud_init"), \
                patch.object(e2e, "ssh_capture", return_value="ubuntu-host"), \
                patch.object(e2e, "inject_late_bootstrap_failure"), \
                patch.object(e2e, "kubectl_capture", side_effect=cluster_read), \
                patch.object(e2e, "kubectl") as kubectl, \
                patch.object(e2e, "run") as run, \
                patch.object(e2e.subprocess, "run", return_value=subprocess.CompletedProcess(
                    ["kubectl"], 0, watch_output(failed, provisioning), "")) as watch, \
                patch.object(e2e, "ssh_cmd") as ssh, \
                patch.object(e2e, "kubernetes_server_version", return_value="v1.34.0"), \
                patch.object(e2e, "wait_for_node_ready"), \
                patch.object(e2e.time, "monotonic", side_effect=itertools.count(0, 100)), \
                patch.object(e2e.time, "sleep"), \
                patch.object(e2e, "bounded_ssh", side_effect=remote_reads):
            e2e._run_ssh_registration_inner("http://runner/branch-agent.tar.gz")

        registration = next(call.args[0] for call in run.call_args_list
                            if "register" in call.args[0])
        self.assertEqual(registration[1:3], ["machine", "register"])
        self.assertEqual(registration[registration.index("--agent-url") + 1],
                         "http://runner/branch-agent.tar.gz")
        self.assertEqual(registration[registration.index("--site") + 1], "e2e")
        manifests = [json.loads(call.kwargs["input"]) for call in kubectl.call_args_list
                     if "input" in call.kwargs]
        configuration = next(doc for doc in manifests if doc["kind"] == "MachineConfiguration")
        self.assertEqual(configuration["spec"]["template"], {
            "kubernetes": {"version": "v1.34.0"},
        })
        patches = [json.loads(call.args[0][-1]) for call in kubectl.call_args_list
                   if call.args[0][0] == "patch"]
        self.assertEqual(patches, [{"spec": {"configurationRef": {"name": "e2e-agent-e2e-config"}}}])
        commands = " ".join(str(call) for call in run.call_args_list + ssh.call_args_list)
        for forbidden in ("manual-bootstrap", "reset", "delete node", "hostnamectl"):
            self.assertNotIn(forbidden, commands)
        self.assertEqual(watch.call_count, 1)
        self.assertEqual(watch.call_args.args[0][:3], [e2e.KUBECTL, "get", "--raw"])
        url = urllib.parse.urlsplit(watch.call_args.args[0][3])
        query = urllib.parse.parse_qs(url.query)
        self.assertEqual(query["resourceVersion"], ["10"])
        self.assertEqual(query["fieldSelector"], ["metadata.name=e2e-agent-e2e"])
        self.assertEqual(query["watch"], ["true"])

    def test_suite_routes_to_registration_not_manual_bootstrap(self):
        invoked = []
        commands = {name: lambda config, name=name: invoked.append(name)
                    for name in e2e.COMMANDS if name != "run-ssh-registration"}
        with patch.dict(e2e.COMMANDS, commands), \
                patch.dict(os.environ, {"AGENT_URL": ""}), \
                patch.object(e2e, "HOST_BASE_OS", "ubuntu2404"), \
                patch.object(e2e, "ISOLATION_MODE", ""), \
                patch.object(e2e, "prepare_agent_artifacts", return_value="http://runner/branch-agent.tar.gz"), \
                patch.object(e2e, "HTTPServer"), patch.object(e2e, "Thread"), \
                patch.object(e2e, "_run_ssh_registration_inner", side_effect=invoked.append):
            e2e.run_suite(e2e.load_node_config(None), "ssh-registration")
        self.assertEqual(invoked, ["http://runner/branch-agent.tar.gz"])


if __name__ == "__main__":
    unittest.main()
